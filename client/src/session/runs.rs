//! Single-owner session runs, held in this process.
//!
//! [`SessionRuns::acquire`] is the one way an agent loop starts on a session:
//! the Web chat path, the follow-up dispatcher and the TUI worker (which
//! `may oneshot` also drives) all hold a [`SessionRunGuard`] while they run.
//! The daemon owns every run, so exclusion is this registry's in-memory map;
//! the guard's [`RunFence`] stamps `session_runtimes.run_id` so run-scoped
//! database commits still verify the run they belong to, and the guard
//! settles the session when the run ends.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_channel::{Receiver, Sender};

use crate::ui_event_bus::{UiEventBus, UiEventTopics};
use may_db::{ChatDb, ChatDbError, RunFence};

/// A live run holds the session.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("session {session_id} already has a run in progress")]
pub struct SessionBusy {
    /// Session whose run is held.
    pub session_id: String,
}

/// Why a run could not be acquired.
#[derive(Debug, thiserror::Error)]
pub enum AcquireError {
    /// Another run holds the session.
    #[error(transparent)]
    Busy(#[from] SessionBusy),
    /// The run's claim could not be written.
    #[error("failed to acquire the session run: {0}")]
    Storage(#[from] ChatDbError),
}

/// Why [`SessionRunGuard::finish`] failed.
#[derive(Debug, thiserror::Error)]
pub enum FinishError {
    /// The end of the run could not be recorded; a background task keeps
    /// retrying it, see [`SessionRunGuard`].
    #[error("failed to record the end of the session run: {0}")]
    Settle(#[source] ChatDbError),
    /// The run was recorded as ended, but looking for follow-up work or
    /// taking the session again failed.
    #[error("the session run ended but follow-up work could not be dispatched: {0}")]
    FollowUp(#[source] ChatDbError),
}

/// Delays between attempts to record the end of a run whose settle failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettleRetry {
    /// Delay before the first retry; each further one doubles it.
    pub initial: std::time::Duration,
    /// Longest delay between two attempts.
    pub max: std::time::Duration,
}

impl Default for SettleRetry {
    fn default() -> Self {
        Self {
            initial: std::time::Duration::from_secs(1),
            max: std::time::Duration::from_mins(1),
        }
    }
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    /// The run finished its work; pending messages may continue it.
    Completed,
    /// The run failed; pending messages wait for the next trigger.
    Failed,
    /// The run was stopped; pending messages wait for the next trigger.
    Cancelled,
}

/// Who asked a run to stop, carried to the run so it can say why it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    /// The user stopped the run (the session stop endpoint).
    User,
    /// The daemon is shutting down and draining its turns.
    DaemonRestarting,
    /// The client that owns the run, a one-shot run's, disconnected.
    ClientDisconnected,
}

/// Starts a detached background task: the settling of a dropped guard.
///
/// The default spawns on the global executor, which only works from a thread
/// inside its runtime; an entrypoint that acquires runs from elsewhere, the
/// web server's request handlers, supplies one bound to its runtime.
pub type Spawner =
    Arc<dyn Fn(std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>) + Send + Sync>;

fn global_spawner() -> Spawner {
    Arc::new(|task| executor_core::spawn(task).detach())
}

/// Process-local view of a live guard.
struct LiveRun {
    fence: RunFence,
    cancel_tx: Sender<CancelReason>,
    steer_pending: Arc<AtomicBool>,
    steer_tx: Sender<()>,
}

/// Live notification of whether a session currently has a pending immediate
/// (`steer`) message waiting for the active run's next turn boundary.
#[derive(Debug)]
pub struct SteerSignal {
    pending: Arc<AtomicBool>,
    changed_rx: Receiver<()>,
}

impl SteerSignal {
    /// Whether an unconsumed `steer` message is currently pending.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    /// Waits for the next steer-pending state update. Returns `false` once the
    /// signal's sender has closed.
    pub async fn changed(&self) -> bool {
        self.changed_rx.recv().await.is_ok()
    }
}

/// Acquires, cancels and inspects session runs.
///
/// Clones share the registry of live guards, so the hooks of a running agent
/// find the fence of the run they belong to.
#[derive(Clone)]
pub struct SessionRuns {
    db: ChatDb,
    ui_event_bus: UiEventBus,
    spawner: Spawner,
    settle_retry: SettleRetry,
    live: Arc<Mutex<HashMap<String, LiveRun>>>,
}

impl std::fmt::Debug for SessionRuns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionRuns").finish_non_exhaustive()
    }
}

impl SessionRuns {
    /// Runs over `db`, publishing state changes on `ui_event_bus`.
    #[must_use]
    pub fn new(db: ChatDb, ui_event_bus: UiEventBus) -> Self {
        Self {
            db,
            ui_event_bus,
            spawner: global_spawner(),
            settle_retry: SettleRetry::default(),
            live: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Retry a failed settle on `settle_retry`'s delays instead of the
    /// defaults.
    #[must_use]
    pub const fn with_settle_retry(mut self, settle_retry: SettleRetry) -> Self {
        self.settle_retry = settle_retry;
        self
    }

    /// Record the end of the run `fence` names until storage accepts it, then
    /// publish the runtime change. The finish is fenced and idempotent, and
    /// a run that no longer holds the row (restart recovery or a later run
    /// owns it) counts as recorded. Attempts wait `settle_retry.initial`,
    /// doubling up to `settle_retry.max`.
    async fn finish_until_recorded(self, fence: RunFence) {
        let mut delay = self.settle_retry.initial;
        loop {
            async_io::Timer::after(delay).await;
            match self.db.finish_session_run(&fence).await {
                Ok(_) => {
                    tracing::info!(
                        session_id = %fence.session_id,
                        "recorded the end of a session run after a storage failure"
                    );
                    self.publish_runtime_change(&fence.session_id);
                    return;
                }
                Err(error) => {
                    tracing::warn!(
                        session_id = %fence.session_id,
                        %error,
                        ?delay,
                        "retrying to record the end of a session run"
                    );
                    delay = (delay * 2).min(self.settle_retry.max);
                }
            }
        }
    }

    /// Spawn background tasks with `spawner` instead of the global executor.
    #[must_use]
    pub fn with_spawner(mut self, spawner: Spawner) -> Self {
        self.spawner = spawner;
        self
    }

    /// Records a request that only refreshed `entry`'s session's prompt
    /// cache with the session's usage, marked as such.
    pub async fn record_keep_warm_request(&self, entry: crate::daemon::types::RequestLogEntry) {
        if let Err(error) = self.db.append_request_log(entry.as_params()).await {
            tracing::warn!(%error, "failed to persist a keep-warm request");
            return;
        }
        self.ui_event_bus.publish(UiEventTopics::REQUEST_LOGS);
    }

    fn live_runs(&self) -> std::sync::MutexGuard<'_, HashMap<String, LiveRun>> {
        self.live.lock().expect("session runs map is poisoned")
    }

    /// Updates whether `session_id` has an unconsumed immediate (`steer`)
    /// message pending and wakes any active run listening on
    /// [`SessionRunGuard::steer`].
    pub fn set_steer_pending(&self, session_id: &str, pending: bool) {
        let live = self.live_runs();
        if let Some(run) = live.get(session_id) {
            run.steer_pending.store(pending, Ordering::SeqCst);
            let _ = run.steer_tx.try_send(());
        }
    }

    fn publish_runtime_change(&self, session_id: &str) {
        self.ui_event_bus
            .publish(UiEventTopics::SESSION_RUNTIMES | UiEventTopics::PROFILE_SESSIONS);
        self.ui_event_bus.publish_session_change(
            session_id,
            may_protocol::session_change::SessionChange::Runtime,
        );
    }

    /// Take the session's run and mark it `Running`.
    ///
    /// # Errors
    /// Returns [`AcquireError::Busy`] while a live run holds the session and
    /// [`AcquireError::Storage`] when the run's claim cannot be written.
    pub async fn acquire(&self, session_id: &str) -> Result<SessionRunGuard, AcquireError> {
        let fence = RunFence {
            session_id: session_id.to_string(),
            run_id: may_protocol::id::new(),
        };
        let (cancel_tx, cancel_rx) = async_channel::bounded(1);
        let steer_pending = Arc::new(AtomicBool::new(false));
        let (steer_tx, steer_rx) = async_channel::bounded(1);
        {
            let mut live = self.live_runs();
            if live.contains_key(session_id) {
                return Err(SessionBusy {
                    session_id: session_id.to_string(),
                }
                .into());
            }
            live.insert(
                session_id.to_string(),
                LiveRun {
                    fence: fence.clone(),
                    cancel_tx,
                    steer_pending: Arc::clone(&steer_pending),
                    steer_tx,
                },
            );
        }
        // The guard owns the registry entry from here on: a drop while the
        // claim is awaited runs its cleanup, whose fenced finish releases a
        // claim that landed and touches nothing for one that did not.
        let (released_tx, released_rx) = async_channel::bounded(1);
        let mut guard = SessionRunGuard {
            runs: self.clone(),
            fence,
            cancel_rx,
            steer: SteerSignal {
                pending: steer_pending,
                changed_rx: steer_rx,
            },
            released_tx: Some(released_tx),
            released_rx,
            settled: false,
        };
        match self.db.claim_session_run(&guard.fence).await {
            Ok(true) => {}
            Ok(false) => {
                guard.disarm();
                return Err(SessionBusy {
                    session_id: session_id.to_string(),
                }
                .into());
            }
            Err(error) => {
                guard.disarm();
                return Err(AcquireError::Storage(error));
            }
        }
        self.publish_runtime_change(&guard.fence.session_id);
        Ok(guard)
    }

    fn unregister(&self, fence: &RunFence) {
        let mut live = self.live_runs();
        if live
            .get(&fence.session_id)
            .is_some_and(|run| run.fence == *fence)
        {
            live.remove(&fence.session_id);
        }
    }

    /// Number of runs currently held.
    #[must_use]
    pub fn live_count(&self) -> usize {
        self.live_runs().len()
    }

    /// Fence of the run currently holding `session_id`.
    #[must_use]
    pub fn live_fence(&self, session_id: &str) -> Option<RunFence> {
        self.live_runs()
            .get(session_id)
            .map(|run| run.fence.clone())
    }

    /// Stop the run holding `session_id`. Returns whether one was signalled.
    #[must_use]
    pub fn cancel(&self, session_id: &str, reason: CancelReason) -> bool {
        self.live_runs()
            .get(session_id)
            .is_some_and(|run| run.cancel_tx.try_send(reason).is_ok())
    }

    /// Sessions currently held by a live run.
    #[must_use]
    pub fn live_session_ids(&self) -> Vec<String> {
        self.live_runs().keys().cloned().collect()
    }

    /// Whether a live run holds the session.
    #[must_use]
    pub fn is_held(&self, session_id: &str) -> bool {
        self.live_runs().contains_key(session_id)
    }

    /// Repair persisted runtime state after a daemon restart; see
    /// [`ChatDb::recover_session_runtimes_after_restart`]. A run cannot
    /// outlive its process, so every session still marked owned is settled.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn recover_after_restart(
        &self,
        previous: may_db::PreviousDaemon,
    ) -> Result<(), ChatDbError> {
        self.db
            .recover_session_runtimes_after_restart(previous)
            .await
    }
}

/// Fires once the run that held a session has released it: its entry is gone
/// from the registry and its database claim is finished.
#[derive(Debug, Clone)]
pub struct RunReleased(Receiver<()>);

impl RunReleased {
    /// A signal that has already fired, for a session nothing holds.
    #[must_use]
    pub fn already_released() -> Self {
        let (tx, rx) = async_channel::bounded(1);
        drop(tx);
        Self(rx)
    }

    /// Waits until the session is released; returns at once when it was.
    pub async fn wait(&self) {
        // Nothing is ever sent: the sender closing is the signal.
        let _ = self.0.recv().await;
    }
}

/// A run's hold on its session.
///
/// Dropping a guard that was not [finished](Self::finish) (a panic or an
/// early return) settles the session in a spawned task, so the session is
/// never left busy.
#[must_use = "dropping the guard ends the run; hold it for the whole run"]
pub struct SessionRunGuard {
    runs: SessionRuns,
    fence: RunFence,
    cancel_rx: Receiver<CancelReason>,
    steer: SteerSignal,
    /// Dropped, which closes the channel behind [`RunReleased`], once the
    /// session is released.
    released_tx: Option<Sender<()>>,
    released_rx: Receiver<()>,
    settled: bool,
}

impl std::fmt::Debug for SessionRunGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionRunGuard")
            .field("fence", &self.fence)
            .finish_non_exhaustive()
    }
}

impl SessionRunGuard {
    /// Session this run holds.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.fence.session_id
    }

    /// Fence for the run's database commits.
    #[must_use]
    pub const fn fence(&self) -> &RunFence {
        &self.fence
    }

    /// Receives a message when the run must stop. The run drops its work and
    /// finishes the guard.
    #[must_use]
    pub const fn cancellation(&self) -> &Receiver<CancelReason> {
        &self.cancel_rx
    }

    /// Live signal tracking whether an immediate (`steer`) message is pending
    /// for this session.
    #[must_use]
    pub const fn steer(&self) -> &SteerSignal {
        &self.steer
    }

    /// Signal that fires once the run has released the session: at the end
    /// of the settle `finish` / `finish_idle` run, or of the cleanup a drop
    /// runs.
    #[must_use]
    pub fn released(&self) -> RunReleased {
        RunReleased(self.released_rx.clone())
    }

    /// Release the registry entry of a claim that did not land; nothing is
    /// left to settle.
    fn disarm(&mut self) {
        self.settled = true;
        self.runs.unregister(&self.fence);
    }

    /// Settle the session: resolve its waiting requests and terminal
    /// resources, move it to `Idle` and clear the run id. Returns whether
    /// the run still held the session; a superseded run leaves the session
    /// to the run that took it.
    async fn settle(&mut self, outcome: RunOutcome) -> Result<bool, ChatDbError> {
        // `settled` is set only once the finish returned, so a settle
        // dropped at the await falls through to `Drop`, which repeats the
        // fenced, idempotent finish. The run leaves the registry first and
        // whatever the finish does: it has ended, so it must not block a new
        // acquire in memory. After a storage error the row keeps naming the
        // run until the background retry lands, so a new acquire in that
        // window gets `Busy` from the conditional claim, which is the truth
        // of the row.
        self.runs.unregister(&self.fence);
        let held = match self.runs.db.finish_session_run(&self.fence).await {
            Ok(held) => held,
            Err(error) => {
                tracing::error!(
                    session_id = %self.fence.session_id,
                    ?outcome,
                    %error,
                    "failed to record the end of a session run; retrying in the background"
                );
                self.settled = true;
                self.released_tx = None;
                let runs = self.runs.clone();
                let fence = self.fence.clone();
                (self.runs.spawner)(Box::pin(runs.finish_until_recorded(fence)));
                return Err(error);
            }
        };
        self.settled = true;
        if !held {
            tracing::warn!(
                session_id = %self.fence.session_id,
                ?outcome,
                "session run ended after another run took the session"
            );
        }
        self.runs.publish_runtime_change(&self.fence.session_id);
        Ok(held)
    }

    /// End the run: settle the session, then look for pending work and take
    /// the run again to continue it. Returns the guard of the continuing
    /// run, `None` when nothing is dispatchable or a run that started
    /// meanwhile will dispatch it when it ends.
    ///
    /// Keeps `released_tx` alive until the follow-up continuation has either
    /// claimed the next run or concluded that nothing is dispatchable, so an
    /// idle worker waiting on [`Self::released`] cannot race ahead of a
    /// pending steer or queued turn and steal the session lock.
    ///
    /// Only a [`RunOutcome::Completed`] run continues.
    ///
    /// # Errors
    /// Returns [`FinishError::Settle`] when the end of the run could not be
    /// recorded: the run has left the registry and a background task retries
    /// the write, and until it lands the row still names the run, so an
    /// acquire gets `Busy`. Returns [`FinishError::FollowUp`] when the run
    /// was recorded as ended and only the follow-up lookup failed.
    pub async fn finish(mut self, outcome: RunOutcome) -> Result<Option<Self>, FinishError> {
        let held = self.settle(outcome).await.map_err(FinishError::Settle)?;
        if outcome != RunOutcome::Completed || !held {
            return Ok(None);
        }
        let session_id = self.fence.session_id.clone();
        let runs = self.runs.clone();
        // The release happens before this check, so a message enqueued while
        // this run held the session and found it busy is seen here.
        let runtime = runs
            .db
            .get_session_runtime(&session_id)
            .await
            .map_err(FinishError::FollowUp)?
            .unwrap_or_default();
        if !runtime.can_dispatch_follow_up() {
            return Ok(None);
        }
        match runs.acquire(&session_id).await {
            Ok(next) => Ok(Some(next)),
            Err(AcquireError::Busy(_)) => Ok(None),
            Err(AcquireError::Storage(error)) => Err(FinishError::FollowUp(error)),
        }
    }

    /// End the run like [`finish`](Self::finish) but never continue it: for
    /// an entrypoint whose own loop dispatches pending work.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] when the end of the run could not be recorded;
    /// see [`FinishError::Settle`].
    pub async fn finish_idle(mut self, outcome: RunOutcome) -> Result<(), ChatDbError> {
        self.settle(outcome).await?;
        Ok(())
    }
}

impl Drop for SessionRunGuard {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        self.runs.unregister(&self.fence);
        tracing::warn!(
            session_id = %self.fence.session_id,
            "session run guard dropped without finishing; settling the session"
        );
        let runs = self.runs.clone();
        let fence = self.fence.clone();
        let released_tx = self.released_tx.take();
        (self.runs.spawner)(Box::pin(async move {
            let _released_tx = released_tx;
            match runs.db.finish_session_run(&fence).await {
                Ok(_) => runs.publish_runtime_change(&fence.session_id),
                Err(error) => tracing::error!(
                    session_id = %fence.session_id,
                    error = %error,
                    "failed to settle a dropped session run"
                ),
            }
        }));
    }
}
