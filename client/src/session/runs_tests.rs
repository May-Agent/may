//! Behaviour of [`SessionRuns`]: one run per session, stop delivery and
//! settling, against a real SQLite database file.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;

use super::{
    AcquireError, CancelReason, FinishError, PendingMessageState, PendingUserMessage,
    PendingUserMessageMode, PersistedAskUserQuestion, PersistedAskUserRequest,
    PersistedPermissionRequest, PersistedPermissionRequestPayload, PersistedWorkspaceRequest,
    PersistedWorkspaceRequestPayload, RunOutcome, SessionRuns, SessionRuntimeService,
    SessionRuntimeState, SettleRetry,
};
use crate::ui_event_bus::UiEventBus;
use may_db::ChatDb;
use may_protocol::permission::PermissionRequestMode;

/// Upper bound on any single wait in this module.
const WAIT_BOUND: Duration = Duration::from_secs(20);

/// Bound `future` by [`WAIT_BOUND`], naming `what` it waits for on expiry.
async fn bounded<T>(what: &str, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(WAIT_BOUND, future)
        .await
        .unwrap_or_else(|_| panic!("timed out after {WAIT_BOUND:?} waiting for {what}"))
}

struct Fixture {
    dir: TempDir,
    service: Arc<SessionRuntimeService>,
}

impl Fixture {
    async fn new(session_ids: &[&str]) -> Self {
        may_protocol::test_support::install_global_executor();
        let dir = tempfile::tempdir().expect("temp dir");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("open database");
        for session_id in session_ids {
            db.create_session(session_id, Some("Session"), Some("test-model"))
                .await
                .expect("create session");
        }
        let bus = UiEventBus::new();
        let home = may_protocol::session_layout::MayHomePaths::new(dir.path().join("home"));
        Self {
            dir,
            service: Arc::new(SessionRuntimeService::new(db, bus, home)),
        }
    }
}

fn pending_message(content: &str) -> PendingUserMessage {
    PendingUserMessage {
        id: None,
        state: PendingMessageState::default(),
        error: None,
        content: content.to_string(),
        attachments: Vec::new(),
        hidden_context_xml: None,
        created_at: jiff::Timestamp::now().to_string(),
        delivery_mode: PendingUserMessageMode::Queue,
    }
}

/// Tasks racing `acquire` on one session: exactly one holder wins every
/// round.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn racing_acquires_yield_exactly_one_holder() {
    const RACERS: usize = 32;
    let fixture = Fixture::new(&["session"]).await;

    for _ in 0..20 {
        let service = fixture.service.clone();
        let racers = (0..RACERS)
            .map(|_| {
                let service = service.clone();
                tokio::spawn(async move { service.runs().acquire("session").await })
            })
            .collect::<Vec<_>>();
        let mut winner = None;
        for racer in racers {
            match racer.await.expect("racer task") {
                Ok(guard) => {
                    assert!(winner.is_none(), "a second run was admitted");
                    winner = Some(guard);
                }
                Err(AcquireError::Busy(_)) => {}
                Err(other) => panic!("unexpected acquire failure: {other:?}"),
            }
        }
        winner
            .expect("one racer must hold the session")
            .finish_idle(RunOutcome::Completed)
            .await
            .expect("release the round's run");
    }
}

/// While a run holds the session, `acquire` is refused with [`SessionBusy`];
/// once it finishes the session is free again.
#[tokio::test]
async fn a_second_acquire_is_busy_until_the_run_finishes() {
    let fixture = Fixture::new(&["session"]).await;
    let service = &fixture.service;

    let run = service.runs().acquire("session").await.expect("acquire");
    let refused = service.runs().acquire("session").await;
    assert!(
        matches!(refused, Err(AcquireError::Busy(ref busy)) if busy.session_id == "session"),
        "a second run must get SessionBusy, got {refused:?}"
    );
    assert_eq!(
        service.get("session").await.expect("runtime").state,
        SessionRuntimeState::Running
    );

    run.finish_idle(RunOutcome::Completed)
        .await
        .expect("run ends");
    service
        .runs()
        .acquire("session")
        .await
        .expect("the session is free once the run ended")
        .finish_idle(RunOutcome::Completed)
        .await
        .expect("second run ends");
}

/// Stop in each waiting state ends `Idle` with the run released.
#[tokio::test]
async fn stop_in_each_waiting_state_ends_idle_with_the_run_released() {
    #[derive(Clone, Copy, Debug)]
    enum Waiting {
        Permission,
        Workspace,
        AskUser,
    }
    let fixture = Fixture::new(&["session"]).await;
    let service = &fixture.service;

    for (waiting, expected) in [
        (Waiting::Permission, SessionRuntimeState::WaitingPermission),
        (Waiting::Workspace, SessionRuntimeState::WaitingWorkspace),
        (Waiting::AskUser, SessionRuntimeState::WaitingAskUser),
    ] {
        let guard = service.runs().acquire("session").await.expect("acquire");
        match waiting {
            Waiting::Permission => {
                service
                    .set_waiting_permission(
                        "session",
                        Some(PersistedPermissionRequest {
                            id: "permission".to_string(),
                            request: PersistedPermissionRequestPayload::new(
                                PermissionRequestMode::Default,
                                "echo hi".to_string(),
                                Some("session".to_string()),
                                None,
                            ),
                        }),
                    )
                    .await
                    .expect("record permission wait");
            }
            Waiting::Workspace => {
                service
                    .set_waiting_workspace(
                        "session",
                        Some(PersistedWorkspaceRequest {
                            id: "workspace".to_string(),
                            request: PersistedWorkspaceRequestPayload {
                                path: "/tmp/project".to_string(),
                                reason: "write access".to_string(),
                                session_id: Some("session".to_string()),
                            },
                        }),
                    )
                    .await
                    .expect("record workspace wait");
            }
            Waiting::AskUser => {
                service
                    .set_waiting_ask_user(
                        "session",
                        Some(PersistedAskUserRequest {
                            id: "ask".to_string(),
                            questions: vec![PersistedAskUserQuestion {
                                section: "default".to_string(),
                                question: "Proceed?".to_string(),
                                option: vec!["yes".to_string()],
                                multi_select: false,
                                secret: None,
                            }],
                        }),
                    )
                    .await
                    .expect("record ask-user wait");
            }
        }
        assert_eq!(
            service.get("session").await.expect("runtime").state,
            expected,
            "{waiting:?}: the session must be waiting before the stop"
        );

        // The stop reaches the run, which ends and settles the session.
        assert!(
            service.runs().cancel("session", CancelReason::User),
            "{waiting:?}: the stop must reach the run"
        );
        bounded(
            "the stop signal on the run's cancellation channel",
            guard.cancellation().recv(),
        )
        .await
        .expect("cancellation channel stays open while the guard lives");
        guard
            .finish_idle(RunOutcome::Cancelled)
            .await
            .expect("finish cancelled run");

        let runtime = service.get("session").await.expect("runtime");
        assert_eq!(runtime.state, SessionRuntimeState::Idle, "{waiting:?}");
        assert!(runtime.waiting_permission.is_none(), "{waiting:?}");
        assert!(runtime.waiting_workspace.is_none(), "{waiting:?}");
        assert!(runtime.waiting_ask_user.is_none(), "{waiting:?}");
        assert!(
            !service.runs().is_held("session"),
            "{waiting:?}: the run must be released"
        );
    }
}

/// A session left waiting with no run (its run died with the process) is
/// settled by the stop itself.
#[tokio::test]
async fn stop_settles_a_waiting_session_that_has_no_run() {
    let fixture = Fixture::new(&["session"]).await;
    let service = &fixture.service;
    service
        .set_waiting_workspace(
            "session",
            Some(PersistedWorkspaceRequest {
                id: "workspace".to_string(),
                request: PersistedWorkspaceRequestPayload {
                    path: "/tmp/project".to_string(),
                    reason: "write access".to_string(),
                    session_id: Some("session".to_string()),
                },
            }),
        )
        .await
        .expect("record workspace wait");

    let runtime = bounded(
        "the stop to settle the orphaned wait",
        service.settle_stopped("session"),
    )
    .await
    .expect("settle");
    assert_eq!(runtime.state, SessionRuntimeState::Idle);
    assert!(!service.runs().is_held("session"));
}

/// A run that finishes `Completed` with a queued message takes the session
/// again for the follow-up.
#[tokio::test]
async fn a_completed_run_with_queued_work_continues() {
    let fixture = Fixture::new(&["session"]).await;
    let service = &fixture.service;

    let run = service.runs().acquire("session").await.expect("acquire");
    service
        .db()
        .set_pending_immediate_message("session", pending_message("follow up"))
        .await
        .expect("queue the follow-up");

    let next = run
        .finish(RunOutcome::Completed)
        .await
        .expect("finish")
        .expect("the queued message starts a follow-up run");
    next.finish_idle(RunOutcome::Completed)
        .await
        .expect("follow-up ends");
    assert!(!service.runs().is_held("session"));
}

/// A run that finishes `Completed` with nothing queued releases for good.
#[tokio::test]
async fn finish_without_pending_work_releases_for_good() {
    let fixture = Fixture::new(&["session"]).await;
    let service = &fixture.service;

    let run = service.runs().acquire("session").await.expect("acquire");
    let next = run.finish(RunOutcome::Completed).await.expect("finish");
    assert!(next.is_none());
    assert!(!service.runs().is_held("session"));
    assert_eq!(
        service.get("session").await.expect("runtime").state,
        SessionRuntimeState::Idle
    );
}

/// Dropping a guard without finishing still settles the session.
#[tokio::test]
async fn dropped_guard_releases_the_session() {
    let fixture = Fixture::new(&["session"]).await;
    let service = &fixture.service;

    let run = service.runs().acquire("session").await.expect("acquire");
    drop(run);

    bounded("the dropped run to settle", async {
        while service.get("session").await.expect("runtime").state != SessionRuntimeState::Idle {
            async_io::Timer::after(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(!service.runs().is_held("session"));
}

/// Restart recovery settles sessions a dead process left owned: waiting
/// requests and takeovers are resolved and the state lands `Idle`.
#[tokio::test]
async fn recovery_settles_sessions_a_dead_run_left_owned() {
    let fixture = Fixture::new(&["stale"]).await;
    let service = &fixture.service;

    // What a dead process leaves behind: a claimed run, a waiting request
    // and a browser takeover.
    let run = service.runs().acquire("stale").await.expect("acquire");
    let stale_fence = run.fence().clone();
    service
        .set_waiting_permission(
            "stale",
            Some(PersistedPermissionRequest {
                id: "permission".to_string(),
                request: PersistedPermissionRequestPayload::new(
                    PermissionRequestMode::Default,
                    "echo hi".to_string(),
                    Some("stale".to_string()),
                    None,
                ),
            }),
        )
        .await
        .expect("record permission wait");
    service
        .db()
        .set_browser_takeover_owner("stale")
        .await
        .expect("takeover");
    std::mem::forget(run); // die without settling, as a crash would

    // Recovery runs at daemon start, before any run exists; the forgotten
    // guard is not in this registry either, so forget it too.
    let fresh = SessionRuntimeService::new(
        service.db(),
        UiEventBus::new(),
        may_protocol::session_layout::MayHomePaths::new(fixture.dir.path().join("home")),
    );
    fresh
        .runs()
        .recover_after_restart(may_db::PreviousDaemon::Stopped)
        .await
        .expect("recovery");

    let runtime = fresh.get("stale").await.expect("runtime");
    assert_eq!(runtime.state, SessionRuntimeState::Idle);
    assert!(runtime.waiting_permission.is_none());
    assert!(
        !service
            .db()
            .get_session_runtime("stale")
            .await
            .expect("runtime")
            .expect("row")
            .interactions
            .is_active()
    );
    // The dead run's fence no longer commits.
    assert!(matches!(
        service.db().finish_session_run(&stale_fence).await,
        Ok(false)
    ));
}

/// Poll `acquire` until the cleanup of a dropped future has freed the session.
async fn acquire_after_drop(service: &SessionRuntimeService) -> super::SessionRunGuard {
    bounded("the session to be free after a dropped future", async {
        loop {
            match service.runs().acquire("session").await {
                Ok(guard) => return guard,
                Err(AcquireError::Busy(_)) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(other) => panic!("unexpected acquire failure: {other:?}"),
            }
        }
    })
    .await
}

/// A handler dropped while `acquire` awaits its claim, after the claim landed,
/// leaves the session free for the next run.
#[tokio::test]
async fn dropping_acquire_at_the_claim_frees_the_session() {
    let fixture = Fixture::new(&["session"]).await;
    let service = &fixture.service;
    let entered = service.db().run_gates.claim.arm();

    let mut acquire = Box::pin(service.runs().acquire("session"));
    tokio::select! {
        _ = &mut acquire => panic!("acquire must suspend at the claim"),
        _ = entered.recv() => {}
    }
    assert!(service.runs().is_held("session"));
    drop(acquire);

    let run = acquire_after_drop(service).await;
    run.finish_idle(RunOutcome::Completed)
        .await
        .expect("finish");
    assert!(!service.runs().is_held("session"));
}

/// A handler dropped while a run settles leaves the session free for the next
/// run: `Drop` repeats the finish.
#[tokio::test]
async fn dropping_settle_at_the_finish_frees_the_session() {
    let fixture = Fixture::new(&["session"]).await;
    let service = &fixture.service;
    let run = service.runs().acquire("session").await.expect("acquire");
    let entered = service.db().run_gates.finish.arm();

    let mut settle = Box::pin(run.finish_idle(RunOutcome::Cancelled));
    tokio::select! {
        _ = &mut settle => panic!("settle must suspend at the finish"),
        _ = entered.recv() => {}
    }
    drop(settle);

    let run = acquire_after_drop(service).await;
    run.finish_idle(RunOutcome::Completed)
        .await
        .expect("finish");
}

/// `settle_stopped` returns once a settle it started was dropped.
#[tokio::test]
async fn settle_stopped_returns_after_a_dropped_settle() {
    let fixture = Fixture::new(&["session"]).await;
    let service = &fixture.service;
    let run = service.runs().acquire("session").await.expect("acquire");
    let entered = service.db().run_gates.finish.arm();

    let mut settle = Box::pin(run.finish_idle(RunOutcome::Cancelled));
    tokio::select! {
        _ = &mut settle => panic!("settle must suspend at the finish"),
        _ = entered.recv() => {}
    }
    drop(settle);

    let runtime = bounded("the stop to settle", service.settle_stopped("session"))
        .await
        .expect("settle");
    assert_eq!(runtime.state, SessionRuntimeState::Idle);
    assert!(!service.runs().is_held("session"));
}

/// Runs over the fixture's database that retry a failed settle within
/// milliseconds.
fn quick_retry_runs(service: &SessionRuntimeService) -> SessionRuns {
    SessionRuns::new(service.db(), UiEventBus::new()).with_settle_retry(SettleRetry {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    })
}

/// Wait until the session's persisted state is `Idle`, without acquiring.
async fn wait_until_idle(service: &SessionRuntimeService) {
    bounded("the retry to record the end of the run", async {
        loop {
            let runtime = service.get("session").await.expect("runtime");
            if runtime.state == SessionRuntimeState::Idle {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

/// A storage error while recording the end of a run is returned and releases
/// the session in memory; a background retry then records the end without any
/// new acquire, and the next run starts.
#[tokio::test]
async fn a_failed_settle_is_retried_until_the_row_is_idle() {
    let fixture = Fixture::new(&["session"]).await;
    let service = &fixture.service;
    let runs = quick_retry_runs(service);
    let run = runs.acquire("session").await.expect("acquire");
    let released = run.released();
    service
        .db()
        .run_gates
        .fail_next_finish
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let error = run
        .finish_idle(RunOutcome::Completed)
        .await
        .expect_err("the injected storage failure is reported");
    assert!(matches!(error, may_db::ChatDbError::Storage(_)));
    assert!(!runs.is_held("session"));
    bounded("the failed settle to release the session", released.wait()).await;

    wait_until_idle(service).await;
    let next = runs
        .acquire("session")
        .await
        .expect("acquire after the retry landed");
    next.finish_idle(RunOutcome::Completed)
        .await
        .expect("finish");
}

/// `finish` reports the failed settle as [`FinishError::Settle`], and the
/// retry frees the row.
#[tokio::test]
async fn a_failed_finish_reports_the_settle_and_is_retried() {
    let fixture = Fixture::new(&["session"]).await;
    let service = &fixture.service;
    let runs = quick_retry_runs(service);
    let run = runs.acquire("session").await.expect("acquire");
    service
        .db()
        .run_gates
        .fail_next_finish
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let error = run
        .finish(RunOutcome::Completed)
        .await
        .expect_err("the injected storage failure is reported");
    assert!(matches!(error, FinishError::Settle(_)));
    assert!(!runs.is_held("session"));

    wait_until_idle(service).await;
    let next = runs
        .acquire("session")
        .await
        .expect("acquire after the retry landed");
    next.finish_idle(RunOutcome::Completed)
        .await
        .expect("finish");
}

#[tokio::test]
async fn steer_enqueue_and_withdraw_toggle_live_run_steer_signal() {
    let fixture = Fixture::new(&["session"]).await;
    let service = &fixture.service;
    let guard = service
        .runs()
        .acquire("session")
        .await
        .expect("acquire live run");
    assert!(!guard.steer().is_pending());

    // Queue-mode messages must not set steer_pending.
    service
        .enqueue(
            "session",
            pending_message("wait until done"),
            PendingUserMessageMode::Queue,
        )
        .await
        .expect("enqueue queue");
    assert!(!guard.steer().is_pending());

    // Steer-mode messages set steer_pending and wake listeners immediately.
    let summary = service
        .enqueue(
            "session",
            pending_message("steer now"),
            PendingUserMessageMode::Steer,
        )
        .await
        .expect("enqueue steer");
    assert!(guard.steer().is_pending());
    assert!(guard.steer().changed().await);

    // Withdrawing the pending steer clears steer_pending back to false.
    let entry_id = summary
        .pending_immediate
        .as_ref()
        .and_then(|msg| msg.id)
        .expect("steer entry id");
    service
        .remove_pending_entry("session", entry_id)
        .await
        .expect("remove steer entry");
    assert!(!guard.steer().is_pending());
    assert!(guard.steer().changed().await);

    guard
        .finish_idle(RunOutcome::Completed)
        .await
        .expect("finish");
}

#[tokio::test]
async fn finish_keeps_released_until_follow_up_run_is_claimed() {
    let fixture = Fixture::new(&["session"]).await;
    let service = &fixture.service;
    let guard = service
        .runs()
        .acquire("session")
        .await
        .expect("acquire live run");
    let released = guard.released();

    service
        .enqueue(
            "session",
            pending_message("follow-up steer"),
            PendingUserMessageMode::Steer,
        )
        .await
        .expect("enqueue steer");

    // Simulate a parked idle worker waiting on `guard.released()` to start a
    // background turn: it must not race ahead of `finish()`'s follow-up claim.
    let racer_runs = service.runs().clone();
    let racer = tokio::spawn(async move {
        released.wait().await;
        racer_runs.acquire("session").await
    });

    let continued = guard
        .finish(RunOutcome::Completed)
        .await
        .expect("finish with pending steer")
        .expect("follow-up run must be claimed before released fires");

    let racer_result = bounded("racer observes release", racer)
        .await
        .expect("racer task");
    assert!(
        matches!(racer_result, Err(AcquireError::Busy(_))),
        "background turn racer must see Busy after follow-up claim: {racer_result:?}"
    );

    // Taking the steer message clears `steer_pending` if it was set on the new run.
    service.runs().set_steer_pending("session", true);
    let popped = service
        .take_next_for_run(continued.fence(), "session")
        .await
        .expect("take next steer")
        .expect("steer message present");
    assert_eq!(popped.content, "follow-up steer");
    assert!(!continued.steer().is_pending());

    continued
        .finish_idle(RunOutcome::Completed)
        .await
        .expect("finish continued");
}
