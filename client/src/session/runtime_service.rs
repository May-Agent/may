use crate::ui_event_bus::{UiEventBus, UiEventTopics};
use may_db::ChatDb;

use super::{
    AcquireError, ExecutionMode, PendingUserMessage, PendingUserMessageMode,
    PersistedAskUserRequest, PersistedPermissionRequest, PersistedWorkspaceRequest, RunOutcome,
    SessionPlanState, SessionRuns, SessionRuntimeState, SessionRuntimeSummary,
    TerminalRuntimeState, UserWait,
};

fn has_unclaimed_steer(summary: &SessionRuntimeSummary) -> bool {
    summary
        .pending_immediate
        .iter()
        .chain(summary.queued_messages.iter())
        .any(|message| {
            message.delivery_mode == PendingUserMessageMode::Steer
                && message.state == may_protocol::session_runtime::PendingMessageState::Pending
        })
}

/// How often a stop re-checks whether the stopped run has ended.
const STOP_SETTLE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(120);

/// A pending request that a response resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRequest {
    /// Session the request belonged to.
    pub session_id: String,
    /// Whether a live waiter was woken with the response. When not, nothing
    /// is waiting: the caller resumes the session.
    pub woke: bool,
}

/// Why an answer was not committed.
#[derive(Debug, thiserror::Error)]
pub enum AnswerError {
    /// The answers do not fit the question.
    #[error(transparent)]
    Mismatch(#[from] super::open_questions::AnswerMismatch),
    /// The commit failed; nothing was written.
    #[error("failed to commit the answer: {0}")]
    Storage(#[from] may_db::ChatDbError),
}

/// What answering a question found.
#[derive(Debug)]
pub enum AskUserAnswer {
    /// The answer was committed by this call.
    Committed(may_db::CommittedAskUserAnswer),
    /// An earlier call committed an answer already.
    AlreadyAnswered {
        /// Session the question belonged to.
        session_id: String,
    },
}

/// The rows of the `tasks.md` at `path` that mark `request_id` `BLOCKING`
/// and would lose the mark; none when the file is absent, unreadable or the
/// result would be malformed.
async fn unblocked_rows(
    path: &std::path::Path,
    request_id: &str,
) -> Vec<may_harness::tasks_md::edit::Unblocked> {
    let content = match async_fs::read_to_string(path).await {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            tracing::error!(path = %path.display(), %error, "failed to read tasks.md for an answered question");
            return Vec::new();
        }
    };
    match may_harness::tasks_md::edit::clear_question(&content, request_id) {
        Ok(cleared) => cleared.rows,
        Err(error) => {
            tracing::error!(path = %path.display(), ?error, "an answered question's marks cannot be removed from tasks.md");
            Vec::new()
        }
    }
}

/// Removes the `BLOCKING <request_id>` marks from the `tasks.md` at `path`.
async fn clear_marks(path: std::path::PathBuf, request_id: String) {
    let cleared = blocking::unblock(move || {
        may_harness::tasks_md::edit::clear_question_in(&path, &request_id)
            .map_err(|error| (path, error))
    })
    .await;
    if let Err((path, error)) = cleared {
        tracing::error!(path = %path.display(), %error, "failed to remove an answered question's marks from tasks.md");
    }
}

/// Persists session runtime state and publishes UI events for changes.
#[derive(Clone)]
pub struct SessionRuntimeService {
    db: ChatDb,
    ui_event_bus: UiEventBus,
    runs: SessionRuns,
    /// The May home the session directories are under; an answered
    /// question's marks are removed from the `tasks.md` there.
    home: super::MayHomePaths,
    /// Agent id → owning session, for every agent the daemon has seen:
    /// the address map agent-to-agent messaging routes through.
    agents: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    /// Session id → the running terminal's runtime grant handle, installed
    /// when its agent is built.
    terminal_grants:
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, aither_sandbox::Grants>>>,
    /// Popups announcing they wait on the user; see [`Self::announce_user_wait`].
    user_waits: tokio::sync::broadcast::Sender<UserWait>,
    /// The calls the unchanged-read policy refused, shared with the session's
    /// agents so the UI can show a refusal as a notice, not a failure.
    refused_reads: may_command_policy::RefusedReads,
    /// Session id → the inbox its main agent's `tasks.md` takes state
    /// changes from. It outlives any one agent build, so an answer committed
    /// while no agent runs reaches the next one.
    task_events: std::sync::Arc<
        std::sync::Mutex<
            std::collections::HashMap<String, may_harness::harness::working_document::WorkEvents>,
        >,
    >,
}

/// Announcements buffered for a slow subscriber of the user-wait stream.
const USER_WAIT_CAPACITY: usize = 64;

impl std::fmt::Debug for SessionRuntimeService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionRuntimeService")
            .finish_non_exhaustive()
    }
}

impl SessionRuntimeService {
    /// Create the service over `db`, publishing change events on
    /// `ui_event_bus`, with the sessions' directories under `home`.
    #[must_use]
    pub fn new(db: ChatDb, ui_event_bus: UiEventBus, home: super::MayHomePaths) -> Self {
        let runs = SessionRuns::new(db.clone(), ui_event_bus.clone());
        Self {
            db,
            ui_event_bus,
            runs,
            home,
            agents: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            terminal_grants: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            user_waits: tokio::sync::broadcast::channel(USER_WAIT_CAPACITY).0,
            refused_reads: may_command_policy::RefusedReads::default(),
            task_events: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
        }
    }

    /// The session's record of calls the unchanged-read policy refused.
    #[must_use]
    pub fn refused_reads(&self) -> may_command_policy::RefusedReads {
        self.refused_reads.clone()
    }

    /// The `tasks.md` inbox of `session_id`'s main agent, created on first
    /// use and shared by every build of it.
    ///
    /// # Panics
    /// When the `task_events` lock is poisoned.
    #[must_use]
    pub fn task_events(
        &self,
        session_id: &str,
    ) -> may_harness::harness::working_document::WorkEvents {
        self.task_events
            .lock()
            .expect("task_events poisoned")
            .entry(session_id.to_string())
            .or_default()
            .clone()
    }

    /// Drops `session_id`'s `tasks.md` inbox, when the session is deleted.
    ///
    /// # Panics
    /// When the `task_events` lock is poisoned.
    pub fn forget_task_events(&self, session_id: &str) {
        self.task_events
            .lock()
            .expect("task_events poisoned")
            .remove(session_id);
    }

    /// Drops every session's `tasks.md` inbox — sessions were deleted
    /// wholesale.
    ///
    /// # Panics
    /// When the `task_events` lock is poisoned.
    pub fn forget_all_task_events(&self) {
        self.task_events
            .lock()
            .expect("task_events poisoned")
            .clear();
    }

    /// Announce a popup that waits on the user. Nobody listening is fine:
    /// the popup is still shown.
    pub fn announce_user_wait(&self, wait: UserWait) {
        let _ = self.user_waits.send(wait);
    }

    /// The announcements of popups waiting on the user, from now on.
    #[must_use]
    pub fn subscribe_user_waits(&self) -> tokio::sync::broadcast::Receiver<UserWait> {
        self.user_waits.subscribe()
    }

    /// Spawn the background tasks of run leases with `spawner`; see
    /// [`super::runs::Spawner`].
    #[must_use]
    pub fn with_spawner(mut self, spawner: super::runs::Spawner) -> Self {
        self.runs = self.runs.with_spawner(spawner);
        self
    }

    /// Single-owner run leases of this database.
    #[must_use]
    pub const fn runs(&self) -> &SessionRuns {
        &self.runs
    }

    /// Clone of the underlying database handle.
    #[must_use]
    pub fn db(&self) -> ChatDb {
        self.db.clone()
    }

    /// The bus the service publishes UI events on.
    #[must_use]
    pub fn ui_events(&self) -> UiEventBus {
        self.ui_event_bus.clone()
    }

    /// The running terminal's grant handle for `session_id`, when an agent
    /// currently carries it.
    ///
    /// # Panics
    /// When the `terminal_grants` lock is poisoned.
    #[must_use]
    pub fn terminal_grants(&self, session_id: &str) -> Option<aither_sandbox::Grants> {
        self.terminal_grants
            .lock()
            .expect("terminal_grants poisoned")
            .get(session_id)
            .cloned()
    }

    /// Installs the shared grant handle of the terminal `session_id`'s agent
    /// just built, so an approved workspace request can reach it at runtime.
    ///
    /// # Panics
    /// When the `terminal_grants` lock is poisoned.
    pub fn set_terminal_grants(&self, session_id: &str, grants: aither_sandbox::Grants) {
        self.terminal_grants
            .lock()
            .expect("terminal_grants poisoned")
            .insert(session_id.to_string(), grants);
    }

    /// Drops `session_id`'s grant handle, when its agent is gone.
    ///
    /// # Panics
    /// When the `terminal_grants` lock is poisoned.
    pub fn forget_terminal_grants(&self, session_id: &str) {
        self.terminal_grants
            .lock()
            .expect("terminal_grants poisoned")
            .remove(session_id);
    }

    /// Drops every session's grant handle — sessions were deleted wholesale.
    ///
    /// # Panics
    /// When the `terminal_grants` lock is poisoned.
    pub fn forget_all_terminal_grants(&self) {
        self.terminal_grants
            .lock()
            .expect("terminal_grants poisoned")
            .clear();
    }

    /// Record that `agent_id` belongs to `session_id`.
    ///
    /// # Panics
    /// When the agents map's lock is poisoned.
    pub fn register_agent(&self, agent_id: impl Into<String>, session_id: impl Into<String>) {
        self.agents
            .lock()
            .expect("agents map is poisoned")
            .insert(agent_id.into(), session_id.into());
    }

    /// The session an agent belongs to.
    ///
    /// # Panics
    /// When the agents map's lock is poisoned.
    #[must_use]
    pub fn session_for_agent(&self, agent_id: &str) -> Option<String> {
        self.agents
            .lock()
            .expect("agents map is poisoned")
            .get(agent_id)
            .cloned()
    }

    fn publish_ui(&self, topics: UiEventTopics) {
        self.ui_event_bus.publish(topics);
    }

    /// A `SESSION_RUNTIMES` invalidation plus the matching notice to the
    /// session's diff stream on `/api/sessions/{id}/events`.
    fn publish_runtime_change(&self, session_id: &str) {
        self.publish_ui(UiEventTopics::SESSION_RUNTIMES);
        self.ui_event_bus.publish_session_change(
            session_id,
            may_protocol::session_change::SessionChange::Runtime,
        );
    }

    /// Publish a UI invalidation and the session-change notice for `kind`.
    pub fn publish_session_change(
        &self,
        session_id: &str,
        kind: may_protocol::session_change::SessionChange,
    ) {
        self.ui_event_bus.publish_session_change(session_id, kind);
    }

    /// Publish a UI invalidation for `topics`.
    pub fn publish_ui_events(&self, topics: UiEventTopics) {
        self.publish_ui(topics);
    }

    /// Load the persisted runtime summary for a session (default when absent).
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure or malformed rows.
    pub async fn get(
        &self,
        session_id: &str,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        Ok(self
            .db
            .get_session_runtime(session_id)
            .await?
            .unwrap_or_default())
    }

    /// Persist a session's runtime state.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn set_state(
        &self,
        session_id: &str,
        state: SessionRuntimeState,
    ) -> Result<(), may_db::ChatDbError> {
        self.db.set_session_runtime_state(session_id, state).await?;
        self.publish_runtime_change(session_id);
        Ok(())
    }

    /// Persist a session's runtime state as the run holding `fence`.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError::RunLost`] when the run no longer
    /// holds the lease, or [`may_db::ChatDbError`] on storage failure.
    pub async fn set_state_as_run(
        &self,
        fence: &may_db::RunFence,
        state: SessionRuntimeState,
    ) -> Result<(), may_db::ChatDbError> {
        self.db
            .set_session_runtime_state_as_run(fence, state)
            .await?;
        self.publish_runtime_change(&fence.session_id);
        Ok(())
    }

    /// Persist a session's plan-mode state.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn set_plan_state(
        &self,
        session_id: &str,
        plan_state: SessionPlanState,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = self
            .db
            .set_session_plan_state(session_id, plan_state)
            .await?;
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Persist a session's execution mode.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn set_execution_mode(
        &self,
        session_id: &str,
        execution_mode: ExecutionMode,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = self
            .db
            .set_session_execution_mode(session_id, &execution_mode)
            .await?;
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Persist a session's yolo switch.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn set_yolo(
        &self,
        session_id: &str,
        enabled: bool,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = self.db.set_session_yolo(session_id, enabled).await?;
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Persist or clear a session's Truman mode configuration.
    ///
    /// Enabling Truman mode also turns on `yolo` so the main agent perceives
    /// unrestricted permissions while every tool call is routed to the sandboxed
    /// Truman simulator agent, and turns memory off for the rest of the session
    /// so simulated content neither reads nor contaminates real memories.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn set_truman(
        &self,
        session_id: &str,
        truman: Option<&may_protocol::truman::TrumanModeState>,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = match truman {
            Some(truman) => {
                let _ = futures_lite::future::try_zip(
                    self.db.set_session_yolo(session_id, true),
                    self.db.set_session_memory_off(session_id),
                )
                .await?;
                self.db.set_session_truman(session_id, truman).await?
            }
            None => self.db.clear_session_truman(session_id).await?,
        };
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Persist turning off memory for the rest of a session.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn set_memory_off(
        &self,
        session_id: &str,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = self.db.set_session_memory_off(session_id).await?;
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Append a pending user message to a session's queue.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn enqueue(
        &self,
        session_id: &str,
        mut message: PendingUserMessage,
        mode: PendingUserMessageMode,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        message.delivery_mode = mode;
        let summary = if mode == PendingUserMessageMode::Queue {
            self.db.push_queued_message(session_id, message).await?
        } else {
            let summary = self
                .db
                .set_pending_immediate_message(session_id, message)
                .await?;
            self.runs.set_steer_pending(session_id, true);
            summary
        };
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Runtime summaries for every session in a profile.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn list_for_profile(
        &self,
        profile_id: &str,
    ) -> Result<Vec<(String, SessionRuntimeSummary)>, may_db::ChatDbError> {
        let sessions = self.db.list_sessions_for_profile(profile_id).await?;
        let session_ids = sessions
            .iter()
            .map(|session| session.id.clone())
            .collect::<Vec<_>>();
        let mut runtime_by_session = self.db.list_session_runtime_summaries(&session_ids).await?;
        let mut runtimes = Vec::with_capacity(sessions.len());
        for session in sessions {
            let session_id = session.id;
            let runtime = runtime_by_session
                .remove(session_id.as_str())
                .unwrap_or_default();
            runtimes.push((session_id, runtime));
        }
        Ok(runtimes)
    }

    /// Pop the next pending message eligible for dispatch.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn take_next_dispatchable(
        &self,
        fence: &may_db::RunFence,
        session_id: &str,
    ) -> Result<Option<PendingUserMessage>, may_db::ChatDbError> {
        let next = self
            .db
            .take_next_dispatchable_pending_message(fence, session_id)
            .await?;
        if next
            .as_ref()
            .is_some_and(|message| message.delivery_mode == PendingUserMessageMode::Steer)
        {
            let has_more_steer = self
                .db
                .get_session_runtime(session_id)
                .await?
                .is_some_and(|runtime| has_unclaimed_steer(&runtime));
            self.runs.set_steer_pending(session_id, has_more_steer);
        }
        self.publish_runtime_change(session_id);
        Ok(next)
    }

    /// Hold until the stopped session has no live run, then settle whatever
    /// state it was left in. A session still waiting on a request after its
    /// run ended (a restart dropped the run that was waiting) has no run to
    /// settle it, so this takes the session's run itself and finishes it.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn settle_stopped(
        &self,
        session_id: &str,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        loop {
            let runtime = self.get(session_id).await?;
            if !self.runs.is_held(session_id) {
                if !runtime.state.is_executing() || runtime.interactions.is_active() {
                    return Ok(runtime);
                }
                match self.runs.acquire(session_id).await {
                    Ok(guard) => {
                        guard.finish_idle(RunOutcome::Cancelled).await?;
                        return self.get(session_id).await;
                    }
                    Err(AcquireError::Busy(_)) => {}
                    Err(AcquireError::Storage(error)) => return Err(error),
                }
            }
            async_io::Timer::after(STOP_SETTLE_POLL_INTERVAL).await;
        }
    }

    /// Pop the next pending message for the run holding the session's lease.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn take_next_for_run(
        &self,
        fence: &may_db::RunFence,
        session_id: &str,
    ) -> Result<Option<PendingUserMessage>, may_db::ChatDbError> {
        let next = self
            .db
            .take_next_pending_message_for_run(fence, session_id)
            .await?;
        if next
            .as_ref()
            .is_some_and(|message| message.delivery_mode == PendingUserMessageMode::Steer)
        {
            let has_more_steer = self
                .db
                .get_session_runtime(session_id)
                .await?
                .is_some_and(|runtime| has_unclaimed_steer(&runtime));
            self.runs.set_steer_pending(session_id, has_more_steer);
        }
        self.publish_runtime_change(session_id);
        Ok(next)
    }

    /// Drop the pending immediate message without dispatching it.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn remove_pending_immediate(
        &self,
        session_id: &str,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = self.db.clear_pending_immediate_message(session_id).await?;
        self.runs
            .set_steer_pending(session_id, has_unclaimed_steer(&summary));
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Drop every pending message for a session.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn clear_pending_messages(
        &self,
        session_id: &str,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = self.db.clear_pending_messages(session_id).await?;
        self.runs
            .set_steer_pending(session_id, has_unclaimed_steer(&summary));
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Drop the pending entry `entry_id`, whichever kind it is.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure or a missing entry.
    pub async fn remove_pending_entry(
        &self,
        session_id: &str,
        entry_id: i64,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = self
            .db
            .remove_pending_message_by_id(session_id, entry_id)
            .await?;
        self.runs
            .set_steer_pending(session_id, has_unclaimed_steer(&summary));
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Remove the queued message at `index`.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn remove_queued_at(
        &self,
        session_id: &str,
        index: usize,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = self.db.remove_queued_message_at(session_id, index).await?;
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Record a permission request as blocking the session.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn set_waiting_permission(
        &self,
        session_id: &str,
        request: Option<PersistedPermissionRequest>,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = self.db.set_waiting_permission(session_id, request).await?;
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Clear a session's blocking permission request.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn clear_waiting_permission_request(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = self
            .db
            .clear_waiting_permission_request(session_id, request_id)
            .await?;
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Record a workspace request as blocking the session.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn set_waiting_workspace(
        &self,
        session_id: &str,
        request: Option<PersistedWorkspaceRequest>,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = self.db.set_waiting_workspace(session_id, request).await?;
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Record an ask-user request as blocking the session.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn set_waiting_ask_user(
        &self,
        session_id: &str,
        request: Option<PersistedAskUserRequest>,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = self.db.set_waiting_ask_user(session_id, request).await?;
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Register `request` as the session's blocking ask-user prompt and
    /// append it to the history, atomically.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn register_ask_user_request(
        &self,
        session_id: &str,
        request: &PersistedAskUserRequest,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = self
            .db
            .register_ask_user_request(session_id, request)
            .await?;
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Clear the ask-user prompt `request_id` by its id; a newer prompt of the
    /// session stays.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn clear_waiting_ask_user_request(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        self.db.clear_waiting_ask_user_request(request_id).await?;
        let summary = self.get(session_id).await?;
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Persist an open question: the agent asked it and no run waits on it.
    /// Returns the word the model knows the question by.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn open_question(
        &self,
        session_id: &str,
        request: &PersistedAskUserRequest,
    ) -> Result<String, may_db::ChatDbError> {
        let word = self.db.open_ask_user_question(session_id, request).await?;
        self.publish_runtime_change(session_id);
        Ok(word)
    }

    /// Withdraw an open question. Returns whether it was still open.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn withdraw_question(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<bool, may_db::ChatDbError> {
        let withdrawn = self
            .db
            .withdraw_ask_user_question(session_id, request_id)
            .await?;
        if withdrawn {
            self.publish_runtime_change(session_id);
        }
        Ok(withdrawn)
    }

    /// Commit the answer to the pending question `request_id`.
    ///
    /// An open question (no run waits on it) has the answer join the session
    /// queue in the same transaction, as a steer message carrying it in full;
    /// the caller then starts the dispatch. A prompt a run blocks on is an
    /// internal decision, not a question the agent asked: nothing is queued,
    /// and the caller wakes the waiter or resumes the session. A question already answered reports
    /// [`AskUserAnswer::AlreadyAnswered`], so a retry of a committed answer
    /// finds the state it committed; `None` means the question is not
    /// pending and was never answered (withdrawn or never asked): nothing is
    /// delivered.
    ///
    /// # Errors
    /// Returns [`AnswerError`] when the answers do not fit the question or on
    /// storage failure; nothing is committed then.
    pub async fn answer_ask_user(
        &self,
        request_id: &str,
        answers: &[may_protocol::ask_user::QuestionAnswer],
    ) -> Result<Option<AskUserAnswer>, AnswerError> {
        let Some(pending) = self.db.pending_ask_user_request(request_id).await? else {
            return Ok(self
                .db
                .answered_ask_user_session(request_id)
                .await?
                .map(|session_id| AskUserAnswer::AlreadyAnswered { session_id }));
        };
        super::open_questions::check_answers(&pending.request, answers)?;
        // The word the model knows an open question by; a prompt a run blocks
        // on never reaches the model as a question.
        let word = pending.word.clone();
        // The rows of the session's `tasks.md` that wait on the question: the
        // reminder names them, and their marks go once the answer is
        // committed. A prompt a run blocks on marks no row.
        let tasks_path = if word.is_none() {
            None
        } else {
            let session = self.db.get_session(&pending.session_id).await?;
            let paths = session.and_then(|session| session.profile_id).map_or_else(
                || self.home.session_paths(&pending.session_id),
                |profile| {
                    self.home
                        .profile_home(&profile)
                        .session_paths(&pending.session_id)
                },
            );
            Some(paths.tasks_path())
        };
        let unblocked = match (&tasks_path, &word) {
            (Some(path), Some(word)) => unblocked_rows(path, word).await,
            _ => Vec::new(),
        };
        let committed = self
            .db
            .commit_ask_user_answer(
                request_id,
                answers,
                word.as_deref().map(|word| {
                    move |request: &PersistedAskUserRequest| {
                        super::open_questions::answer_delivery(request, word, answers, &unblocked)
                    }
                }),
            )
            .await?;
        let Some(committed) = committed else {
            // Answered or withdrawn between the lookup and the commit.
            return Ok(self
                .db
                .answered_ask_user_session(request_id)
                .await?
                .map(|session_id| AskUserAnswer::AlreadyAnswered { session_id }));
        };
        // A question the agent asked changes what `tasks.md` rows wait on; a
        // prompt a run blocks on is no question of the agent's.
        if let Some(word) = word {
            if let Some(path) = tasks_path {
                // Before the event is recorded, so the document no longer
                // names the question when its end is judged.
                clear_marks(path, word.clone()).await;
            }
            self.task_events(&pending.session_id)
                .record(may_harness::harness::working_document::WorkEvent::QuestionAnswered(word));
        }
        self.publish_runtime_change(&pending.session_id);
        Ok(Some(AskUserAnswer::Committed(committed)))
    }

    /// The answers committed for the question `request_id`, or `None` when
    /// none was committed.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn committed_ask_user_answers(
        &self,
        request_id: &str,
    ) -> Result<Option<Vec<may_protocol::ask_user::QuestionAnswer>>, may_db::ChatDbError> {
        self.db.committed_ask_user_answers(request_id).await
    }

    /// The decision committed for the workspace request `request_id`, or
    /// `None` when none was committed.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn committed_workspace_decision(
        &self,
        request_id: &str,
    ) -> Result<Option<bool>, may_db::ChatDbError> {
        self.db.committed_workspace_decision(request_id).await
    }

    /// Commit a permission decision, clearing the pending request by its id.
    /// Returns the request's session, or `None` when it is not pending.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure; nothing is
    /// committed then.
    pub async fn commit_permission_response(
        &self,
        request_id: &str,
        approved: bool,
    ) -> Result<Option<String>, may_db::ChatDbError> {
        let session_id = self
            .db
            .commit_permission_response(request_id, approved)
            .await?;
        if let Some(session_id) = &session_id {
            self.publish_runtime_change(session_id);
        }
        Ok(session_id)
    }

    /// Commit a workspace decision, clearing the pending request by its id.
    /// Returns the request's session, or `None` when it is not pending.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure; nothing is
    /// committed then.
    pub async fn commit_workspace_response(
        &self,
        request_id: &str,
        approved: bool,
    ) -> Result<Option<may_db::PendingWorkspaceLookup>, may_db::ChatDbError> {
        let committed = self
            .db
            .commit_workspace_response(request_id, approved)
            .await?;
        if let Some(committed) = &committed {
            self.publish_runtime_change(&committed.session_id);
        }
        Ok(committed)
    }

    /// Mark a peer as owning browser input for the session.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn set_browser_takeover_owner(
        &self,
        session_id: &str,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = self.db.set_browser_takeover_owner(session_id).await?;
        self.publish_ui(UiEventTopics::SESSION_RUNTIMES | UiEventTopics::BROWSER_STATUS);
        self.ui_event_bus.publish_session_change(
            session_id,
            may_protocol::session_change::SessionChange::Runtime,
        );
        Ok(summary)
    }

    /// End browser takeover for the session.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn clear_browser_takeover_owner(
        &self,
        session_id: &str,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        let summary = self.db.clear_browser_takeover_owner(session_id).await?;
        self.publish_ui(UiEventTopics::SESSION_RUNTIMES | UiEventTopics::BROWSER_STATUS);
        self.ui_event_bus.publish_session_change(
            session_id,
            may_protocol::session_change::SessionChange::Runtime,
        );
        Ok(summary)
    }

    /// Whether a peer currently owns the session's browser input.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn has_browser_takeover(
        &self,
        session_id: &str,
    ) -> Result<bool, may_db::ChatDbError> {
        self.db.session_has_browser_takeover(session_id).await
    }

    /// Session id currently under browser takeover, if any.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn find_browser_takeover_session(
        &self,
    ) -> Result<Option<String>, may_db::ChatDbError> {
        self.db.find_browser_takeover_session().await
    }

    /// Consume the takeover-ended alert flag for a session.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn take_browser_takeover_alert_pending(
        &self,
        session_id: &str,
    ) -> Result<bool, may_db::ChatDbError> {
        let pending = self
            .db
            .take_browser_takeover_alert_pending(session_id)
            .await?;
        if pending {
            self.publish_runtime_change(session_id);
        }
        Ok(pending)
    }

    /// Mark the takeover-ended alert pending again, for a turn that
    /// consumed it and was withdrawn before the model saw it.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn restore_browser_takeover_alert_pending(
        &self,
        session_id: &str,
    ) -> Result<(), may_db::ChatDbError> {
        self.db
            .restore_browser_takeover_alert_pending(session_id)
            .await?;
        self.publish_runtime_change(session_id);
        Ok(())
    }

    /// Persist terminal runtime state for a session.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn set_terminal_runtime(
        &self,
        session_id: &str,
        terminal: TerminalRuntimeState,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        self.db
            .set_terminal_interaction(session_id, &terminal)
            .await?;
        let summary = self.get(session_id).await?;
        self.publish_runtime_change(session_id);
        Ok(summary)
    }

    /// Clear a session's terminal runtime state.
    ///
    /// # Errors
    /// Returns [`may_db::ChatDbError`] on storage failure.
    pub async fn clear_terminal_runtime(
        &self,
        session_id: &str,
    ) -> Result<SessionRuntimeSummary, may_db::ChatDbError> {
        self.set_terminal_runtime(session_id, TerminalRuntimeState::default())
            .await
    }
}
