//! Permission triage and escalation router for May Bots.
//!
//! Delegated workers and bot-supervised sessions route every permission gate
//! (`unsafe`, `ssh`, `publish`, `workspace`) through [`BotApprovalRouter`]:
//! - Under [`GatePolicy::AutoApprove`], requests approve at once.
//! - Under [`GatePolicy::BotTriage`], the requester is held under
//!   [`ApprovalPause`] WITHOUT emitting `UserWait` or push notifications while
//!   the owning bot evaluates it via `decide_approval`.
//! - Only when the bot calls `Escalate { note }` (or under
//!   [`GatePolicy::AlwaysEscalate`]) is the request promoted to a user-visible
//!   `UserWait` approval card + push notification carrying `note`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aither_core::llm::{Approval, ApprovalRequest, Approver, ApproverFailure, ToolCallId};
use aither_sandbox::{DomainApprover, DomainRequest};
use may_db::{ChatDb, NewBotApproval, NewBotInboxEntry};
use may_harness::harness::approval_pause::ApprovalPause;
use may_protocol::bot::{
    BotApprovalDecision, BotApprovalGate, BotApprovalItem, BotApprovalStatus, BotInboxKind,
    BotSseEvent, GatePolicy,
};
use may_protocol::layout_consts::SSH_KIND;

use crate::agent::permission::UNSANDBOXED_KIND;
use crate::notification::{NotificationPayload, NotificationService};
use crate::session::{SessionRuntimeService, UserAsk, UserWait};
use crate::sleep::SleepState;
use crate::ui_event_bus::{UiEventBus, UiEventTopics};

/// Outcome returned to a parked requester once its approval resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalOutcome {
    /// Approved by policy, bot, or escalated human user.
    Approved,
    /// Denied with a human-readable explanation.
    Denied(String),
}

impl ApprovalOutcome {
    /// Converts to an [`aither_core::llm::Approval`].
    #[must_use]
    pub fn into_aither(self) -> Approval {
        match self {
            Self::Approved => Approval::Approved,
            Self::Denied(reason) => Approval::Denied { reason },
        }
    }

    /// Whether approved.
    #[must_use]
    pub const fn is_approved(&self) -> bool {
        matches!(self, Self::Approved)
    }
}

/// Errors returned when deciding or resolving a bot approval.
#[derive(Debug, thiserror::Error)]
pub enum BotApprovalError {
    /// No pending approval matches the id for that bot.
    #[error("no pending approval request `{0}` found")]
    NotFound(String),
    /// Approval belongs to another bot.
    #[error("approval request `{0}` does not belong to this bot")]
    Unauthorized(String),
    /// Approval was already resolved.
    #[error("approval request `{0}` is already resolved")]
    AlreadyResolved(String),
    /// Approval was escalated; only the user may resolve it now.
    #[error("approval request `{0}` is awaiting the user")]
    Escalated(String),
    /// The stored request changed state before this decision was recorded
    /// (a concurrent decider won the guarded update).
    #[error("approval request `{0}` changed state before the decision was recorded")]
    Stale(String),
    /// Database error.
    #[error(transparent)]
    Db(#[from] may_db::ChatDbError),
}

struct ParkedApproval {
    bot_id: String,
    gate: BotApprovalGate,
    requester_kind: String,
    requester_id: String,
    subject: String,
    tx: async_channel::Sender<ApprovalOutcome>,
}

/// Shared callback that wakes a bot's resident inbox loop.
pub type BotWakeFn = Arc<dyn Fn(&str) + Send + Sync>;

/// Shared callback publishing a live [`BotSseEvent`] onto `/api/events`.
pub type BotEventPublishFn = Arc<dyn Fn(BotSseEvent) + Send + Sync>;

/// Coordinates permission triage across all bots, delegated workers, and
/// bot-supervised sessions.
#[derive(Clone)]
pub struct BotApprovalRouter {
    db: ChatDb,
    runtime_service: Option<Arc<SessionRuntimeService>>,
    notification_service: Option<Arc<NotificationService>>,
    sleep: Option<Arc<SleepState>>,
    ui_event_bus: UiEventBus,
    parked: Arc<Mutex<HashMap<String, ParkedApproval>>>,
    wake_bot: BotWakeFn,
    publish_event: BotEventPublishFn,
}

impl std::fmt::Debug for BotApprovalRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BotApprovalRouter").finish_non_exhaustive()
    }
}

impl BotApprovalRouter {
    /// Creates a new router wired to `db`, `ui_event_bus`, and bot wake/event callbacks.
    #[must_use]
    pub fn new(
        db: ChatDb,
        ui_event_bus: UiEventBus,
        wake_bot: BotWakeFn,
        publish_event: BotEventPublishFn,
    ) -> Self {
        Self {
            db,
            runtime_service: None,
            notification_service: None,
            sleep: None,
            ui_event_bus,
            parked: Arc::new(Mutex::new(HashMap::new())),
            wake_bot,
            publish_event,
        }
    }

    /// Attaches the session runtime service so escalated requests announce `UserWait`.
    #[must_use]
    pub fn with_runtime_service(mut self, runtime: Arc<SessionRuntimeService>) -> Self {
        self.runtime_service = Some(runtime);
        self
    }

    /// Attaches `NotificationService` so escalated requests push native notifications carrying `note`.
    #[must_use]
    pub fn with_notifications(mut self, notifications: Arc<NotificationService>) -> Self {
        self.notification_service = Some(notifications);
        self
    }

    /// Attaches `SleepState` so push notifications honor sleep mode.
    #[must_use]
    pub fn with_sleep(mut self, sleep: Arc<SleepState>) -> Self {
        self.sleep = Some(sleep);
        self
    }

    /// Submits a permission gate request from a delegated worker or supervised session
    /// and waits under `pause` until resolved by policy, the bot, or an escalated user.
    ///
    /// # Errors
    /// Returns [`BotApprovalError`] on storage failure.
    ///
    /// # Panics
    /// Panics if the internal parked-approval mutex is poisoned.
    #[allow(clippy::too_many_arguments)]
    pub async fn request(
        &self,
        bot_id: &str,
        requester_kind: &str,
        requester_id: &str,
        gate: BotApprovalGate,
        subject: &str,
        reason: Option<&str>,
        pause: &ApprovalPause,
        call: Option<ToolCallId>,
    ) -> Result<ApprovalOutcome, BotApprovalError> {
        self.request_inner(
            bot_id,
            requester_kind,
            requester_id,
            gate,
            subject,
            reason,
            pause,
            call,
            None,
        )
        .await
    }

    /// [`Self::request`] internals; when `stop_rx` is supplied the wait also
    /// ends when it fires: the persisted request is then denied (unless a
    /// decider already resolved it) and the parked waiter is dropped, so a
    /// late approval can never reach a requester that was stopped.
    ///
    /// # Errors
    /// Returns [`BotApprovalError`] on storage failure.
    ///
    /// # Panics
    /// Panics if the internal parked-approval mutex is poisoned.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn request_inner(
        &self,
        bot_id: &str,
        requester_kind: &str,
        requester_id: &str,
        gate: BotApprovalGate,
        subject: &str,
        reason: Option<&str>,
        pause: &ApprovalPause,
        call: Option<ToolCallId>,
        stop_rx: Option<&async_channel::Receiver<()>>,
    ) -> Result<ApprovalOutcome, BotApprovalError> {
        let _pause_hold = pause.hold(call);

        let policy = self
            .db
            .get_bot(bot_id)
            .await?
            .map_or(GatePolicy::BotTriage, |row| {
                row.approval_policy.for_gate(gate)
            });

        let request_id = crate::id::new();

        if policy == GatePolicy::AutoApprove {
            let item = self
                .db
                .create_bot_approval(NewBotApproval {
                    request_id: &request_id,
                    bot_id,
                    requester_kind,
                    requester_id,
                    gate,
                    subject,
                    reason,
                    status: BotApprovalStatus::Approved,
                    decision_note: Some("auto-approved by bot policy"),
                })
                .await?;
            self.emit_approval(item);
            return Ok(ApprovalOutcome::Approved);
        }

        let (tx, rx) = async_channel::bounded(1);
        {
            self.parked
                .lock()
                .expect("bot approval parked lock")
                .insert(
                    request_id.clone(),
                    ParkedApproval {
                        bot_id: bot_id.to_string(),
                        gate,
                        requester_kind: requester_kind.to_string(),
                        requester_id: requester_id.to_string(),
                        subject: subject.to_string(),
                        tx,
                    },
                );
        }

        let initial_status = if policy == GatePolicy::AlwaysEscalate {
            BotApprovalStatus::Escalated
        } else {
            BotApprovalStatus::PendingBot
        };
        let initial_note = (policy == GatePolicy::AlwaysEscalate)
            .then_some("escalated directly by bot approval policy");

        let item = self
            .db
            .create_bot_approval(NewBotApproval {
                request_id: &request_id,
                bot_id,
                requester_kind,
                requester_id,
                gate,
                subject,
                reason,
                status: initial_status,
                decision_note: initial_note,
            })
            .await?;
        self.emit_approval(item.clone());

        if policy == GatePolicy::AlwaysEscalate {
            self.promote_to_user_wait(&item, initial_note.unwrap_or_default())
                .await;
        } else {
            // BotTriage: enqueue to bot_inbox WITHOUT emitting UserWait or push notifications!
            let body = format!(
                "Approval request `{request_id}` ({gate}) from {requester_kind} `{requester_id}`:\nSubject: {subject}{}",
                reason.map_or_else(String::new, |r| format!("\nReason: {r}"))
            );
            let meta = serde_json::json!({
                "request_id": request_id,
                "gate": gate.as_str(),
                "requester_kind": requester_kind,
                "requester_id": requester_id,
            })
            .to_string();
            let _ = self
                .db
                .enqueue_bot_inbox(NewBotInboxEntry {
                    bot_id,
                    kind: BotInboxKind::ApprovalRequest,
                    sender_id: Some(requester_id),
                    sender_name: Some(requester_kind),
                    body: &body,
                    meta_json: Some(&meta),
                })
                .await?;
            (self.wake_bot)(bot_id);
        }

        let outcome = match stop_rx {
            Some(stop) => match futures_lite::future::race(async { rx.recv().await.ok() }, async {
                let _ = stop.recv().await;
                None
            })
            .await
            {
                Some(outcome) => outcome,
                None => self.deny_stopped(&request_id).await?,
            },
            None => rx.recv().await.unwrap_or_else(|_| {
                ApprovalOutcome::Denied("approval request cancelled".to_string())
            }),
        };
        Ok(outcome)
    }

    /// Denies a still-open request because its requester was stopped: drops the
    /// parked waiter first, then writes `Denied` through a single guarded
    /// update so a decider that already resolved the row is never overridden.
    /// Denial still wins for the stopped requester when the update did not
    /// apply, and a storage error surfaces instead of stranding the row.
    ///
    /// # Errors
    /// Returns [`BotApprovalError::Db`] on storage failure.
    async fn deny_stopped(&self, request_id: &str) -> Result<ApprovalOutcome, BotApprovalError> {
        const NOTE: &str = "worker stopped while awaiting approval";
        self.parked
            .lock()
            .expect("bot approval parked lock")
            .remove(request_id);
        if let Some(updated) = self.db.deny_stopped_bot_approval(request_id, NOTE).await? {
            self.emit_approval(updated);
        }
        Ok(ApprovalOutcome::Denied(NOTE.to_string()))
    }

    /// Resolves a parked approval request via the bot's `decide_approval` tool.
    ///
    /// Once the bot has escalated a request, the final decision belongs to the
    /// user alone: `approve`, `deny`, and re-`escalate` all fail while the
    /// request is `awaiting the user`, including requests that were escalated
    /// at once by an `always_escalate` gate policy.
    ///
    /// # Errors
    /// Returns [`BotApprovalError`] if unknown, unauthorized, awaiting the
    /// user, already resolved, or lost to a concurrent decision.
    pub async fn decide_by_bot(
        &self,
        bot_id: &str,
        request_id: &str,
        decision: BotApprovalDecision,
    ) -> Result<BotApprovalItem, BotApprovalError> {
        let existing = self
            .db
            .get_bot_approval(request_id)
            .await?
            .ok_or_else(|| BotApprovalError::NotFound(request_id.to_string()))?;
        if existing.bot_id != bot_id {
            return Err(BotApprovalError::Unauthorized(request_id.to_string()));
        }
        if existing.status == BotApprovalStatus::Escalated {
            return Err(BotApprovalError::Escalated(request_id.to_string()));
        }
        if matches!(
            existing.status,
            BotApprovalStatus::Approved | BotApprovalStatus::Denied
        ) {
            return Err(BotApprovalError::AlreadyResolved(request_id.to_string()));
        }

        match decision {
            BotApprovalDecision::Approve => {
                let updated = self
                    .transition(&existing, BotApprovalStatus::Approved, "approved by bot")
                    .await?;
                self.wake_parked(request_id, ApprovalOutcome::Approved);
                self.emit_approval(updated.clone());
                Ok(updated)
            }
            BotApprovalDecision::Deny { reason } => {
                let updated = self
                    .transition(&existing, BotApprovalStatus::Denied, &reason)
                    .await?;
                self.wake_parked(request_id, ApprovalOutcome::Denied(reason));
                self.emit_approval(updated.clone());
                Ok(updated)
            }
            BotApprovalDecision::Escalate { note } => {
                let updated = self
                    .transition(&existing, BotApprovalStatus::Escalated, &note)
                    .await?;
                self.emit_approval(updated.clone());
                self.promote_to_user_wait(&updated, &note).await;
                Ok(updated)
            }
        }
    }

    /// Resolves an escalated (or pending) approval from a human user action (REST / TUI / Web UI).
    ///
    /// # Errors
    /// Returns [`BotApprovalError`] if unknown, already resolved, or lost to a
    /// concurrent decision.
    pub async fn resolve_by_user(
        &self,
        request_id: &str,
        approved: bool,
        reason: Option<String>,
    ) -> Result<BotApprovalItem, BotApprovalError> {
        let existing = self
            .db
            .get_bot_approval(request_id)
            .await?
            .ok_or_else(|| BotApprovalError::NotFound(request_id.to_string()))?;
        if matches!(
            existing.status,
            BotApprovalStatus::Approved | BotApprovalStatus::Denied
        ) {
            return Err(BotApprovalError::AlreadyResolved(request_id.to_string()));
        }
        let status = if approved {
            BotApprovalStatus::Approved
        } else {
            BotApprovalStatus::Denied
        };
        let note = if approved {
            "approved by user".to_string()
        } else {
            reason.unwrap_or_else(|| "denied by user".to_string())
        };
        let updated = self.transition(&existing, status, &note).await?;
        let outcome = if approved {
            ApprovalOutcome::Approved
        } else {
            ApprovalOutcome::Denied(note)
        };
        self.wake_parked(request_id, outcome);
        self.emit_approval(updated.clone());
        Ok(updated)
    }

    /// Records a decision through the compare-and-swap update: the row moves to
    /// `status` only while it still holds `existing`'s status, and a lost race
    /// is a [`BotApprovalError::Stale`] with no side effects — the decider that
    /// won is the only one that wakes the parked requester, emits the SSE
    /// event, and promotes to `UserWait`.
    ///
    /// # Errors
    /// Returns [`BotApprovalError::Stale`] when the guarded update did not
    /// apply, or [`BotApprovalError::Db`] on storage failure.
    async fn transition(
        &self,
        existing: &BotApprovalItem,
        status: BotApprovalStatus,
        note: &str,
    ) -> Result<BotApprovalItem, BotApprovalError> {
        self.db
            .update_bot_approval_status(&existing.request_id, existing.status, status, Some(note))
            .await?
            .ok_or_else(|| BotApprovalError::Stale(existing.request_id.clone()))
    }

    /// Returns whether `request_id` is currently parked waiting for a decision.
    ///
    /// # Panics
    /// Panics if the internal parked-approval mutex is poisoned.
    #[must_use]
    pub fn is_parked(&self, request_id: &str) -> bool {
        self.parked
            .lock()
            .expect("bot approval parked lock")
            .contains_key(request_id)
    }

    /// Builds an [`Approver`] for a top-level delegated worker owned by `bot_id`,
    /// routing `unsafe` and `ssh` gates to `decide_approval` rather than hard-refusing.
    #[must_use]
    pub fn approver_for_delegate(
        &self,
        bot_id: impl Into<String>,
        agent_id: impl Into<String>,
        pause: ApprovalPause,
    ) -> DelegatedWorkerApprover {
        DelegatedWorkerApprover {
            router: self.clone(),
            bot_id: bot_id.into(),
            agent_id: agent_id.into(),
            pause,
        }
    }

    fn wake_parked(&self, request_id: &str, outcome: ApprovalOutcome) {
        let entry = self
            .parked
            .lock()
            .expect("bot approval parked lock")
            .remove(request_id);
        if let Some(parked) = entry {
            let _ = parked.tx.try_send(outcome);
            let _ = (
                &parked.bot_id,
                parked.gate,
                &parked.requester_kind,
                &parked.requester_id,
                &parked.subject,
            );
        }
    }

    fn emit_approval(&self, approval: BotApprovalItem) {
        (self.publish_event)(BotSseEvent::BotApproval { approval });
        self.ui_event_bus.publish(UiEventTopics::BOTS);
    }

    async fn promote_to_user_wait(&self, item: &BotApprovalItem, note: &str) {
        let summary = if note.trim().is_empty() {
            format!("[{}] {}", item.gate, item.subject)
        } else {
            format!(
                "[{}] {} — Bot note: {}",
                item.gate,
                item.subject,
                note.trim()
            )
        };

        if let Some(runtime) = &self.runtime_service {
            let ask = match item.gate {
                BotApprovalGate::Workspace => UserAsk::Workspace {
                    path: summary.clone(),
                },
                BotApprovalGate::Publish => UserAsk::permission(
                    may_protocol::permission::PermissionRequestMode::Publish,
                    &summary,
                ),
                BotApprovalGate::Unsafe => UserAsk::permission(
                    may_protocol::permission::PermissionRequestMode::Unsafe,
                    &summary,
                ),
                BotApprovalGate::Ssh => UserAsk::permission(
                    may_protocol::permission::PermissionRequestMode::Ssh,
                    &summary,
                ),
            };
            runtime.announce_user_wait(UserWait {
                session_id: item.bot_id.clone(),
                ask,
            });
        }

        if let Some(notifications) = &self.notification_service {
            let asleep = self.sleep.as_ref().is_some_and(|sleep| sleep.is_asleep());
            if !asleep {
                let _ = notifications
                    .send_payload(NotificationPayload {
                        notification_id: None,
                        title: format!("Bot approval escalated ({})", item.gate),
                        body: summary,
                        session_id: Some(item.bot_id.clone()),
                        profile_id: None,
                    })
                    .await;
            }
        }
    }
}

/// [`Approver`] for a top-level delegated worker: routes `unsandboxed` and `ssh`
/// gates through [`BotApprovalRouter`] instead of hard-refusing SSH like ordinary
/// ephemeral subagents.
#[derive(Debug, Clone)]
pub struct DelegatedWorkerApprover {
    router: BotApprovalRouter,
    bot_id: String,
    agent_id: String,
    pause: ApprovalPause,
}

impl Approver for DelegatedWorkerApprover {
    async fn approve(&self, request: ApprovalRequest) -> Result<Approval, ApproverFailure> {
        let gate = match request.kind().as_str() {
            UNSANDBOXED_KIND => BotApprovalGate::Unsafe,
            SSH_KIND => BotApprovalGate::Ssh,
            other => {
                return Ok(Approval::Denied {
                    reason: format!("nothing approves a `{other}` request here"),
                });
            }
        };
        let call = request.call().map(|identity| identity.call().clone());
        let subject = if gate == BotApprovalGate::Ssh {
            request
                .reason()
                .filter(|r| !r.is_empty())
                .unwrap_or_else(|| request.subject())
        } else {
            request.subject()
        };
        match self
            .router
            .request(
                &self.bot_id,
                "delegate",
                &self.agent_id,
                gate,
                subject,
                request.reason(),
                &self.pause,
                call,
            )
            .await
        {
            Ok(outcome) => Ok(outcome.into_aither()),
            Err(error) => Err(ApproverFailure::new(error)),
        }
    }
}

impl DomainApprover for DelegatedWorkerApprover {
    fn approve(&self, _request: &DomainRequest) -> impl std::future::Future<Output = bool> + Send {
        std::future::ready(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use may_db::NewBotRow;
    use may_protocol::bot::BotApprovalPolicy;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;

    #[tokio::test]
    async fn bot_triage_holds_without_user_wait_and_escalates_on_decide_approval() {
        let dir = tempdir().expect("tempdir");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db");
        let bus = UiEventBus::new();
        let runtime = Arc::new(SessionRuntimeService::new(
            db.clone(),
            bus.clone(),
            may_protocol::session_layout::MayHomePaths::new(dir.path().to_path_buf()),
        ));
        let mut user_waits = runtime.subscribe_user_waits();

        let policy = BotApprovalPolicy::default();
        db.create_bot(NewBotRow {
            id: "bot-a",
            agent_id: "bold-cedar-hawk",
            name: "Triage Bot",
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: &policy,
        })
        .await
        .expect("bot");

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_clone = wakes.clone();
        let wake_notify = Arc::new(tokio::sync::Notify::new());
        let wake_notify_clone = wake_notify.clone();
        let router = BotApprovalRouter::new(
            db.clone(),
            bus,
            Arc::new(move |_| {
                wakes_clone.fetch_add(1, Ordering::SeqCst);
                wake_notify_clone.notify_waiters();
            }),
            Arc::new(|_| {}),
        )
        .with_runtime_service(runtime);

        let pause = ApprovalPause::new();
        let req_router = router.clone();
        let req_pause = pause.clone();
        let notified = wake_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let waiter = tokio::spawn(async move {
            req_router
                .request(
                    "bot-a",
                    "delegate",
                    "swift-pine-wolf",
                    BotApprovalGate::Ssh,
                    "prod-box.internal",
                    Some("deploy release"),
                    &req_pause,
                    None,
                )
                .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(5), notified)
            .await
            .expect("bot wake callback must fire within 5s");
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            1,
            "bot must be woken for triage"
        );
        assert!(
            user_waits.try_recv().is_err(),
            "UserWait must NOT fire while bot is triaging"
        );

        let pending = db.list_bot_approvals("bot-a").await.expect("list");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].status, BotApprovalStatus::PendingBot);
        let req_id = pending[0].request_id.clone();

        // Bot escalates with note -> emits UserWait carrying note!
        let escalated = router
            .decide_by_bot(
                "bot-a",
                &req_id,
                BotApprovalDecision::Escalate {
                    note: "Production SSH deploy needs human sign-off".to_string(),
                },
            )
            .await
            .expect("escalate");
        assert_eq!(escalated.status, BotApprovalStatus::Escalated);
        let wait_event = user_waits
            .try_recv()
            .expect("UserWait MUST fire after Escalate");
        assert_eq!(wait_event.session_id, "bot-a");

        // While the request awaits the user, the bot may not approve, deny, or
        // escalate it again — escalation hands the decision to the user alone.
        for decision in [
            BotApprovalDecision::Approve,
            BotApprovalDecision::Deny {
                reason: "bot overrules escalation".to_string(),
            },
            BotApprovalDecision::Escalate {
                note: "second escalation".to_string(),
            },
        ] {
            assert!(
                matches!(
                    router
                        .decide_by_bot("bot-a", &req_id, decision)
                        .await
                        .expect_err("bot decision on escalated request must fail"),
                    BotApprovalError::Escalated(_)
                ),
                "decide_approval on an escalated request must report `awaiting the user`"
            );
        }
        assert_eq!(
            db.get_bot_approval(&req_id)
                .await
                .expect("get")
                .expect("row")
                .status,
            BotApprovalStatus::Escalated,
            "rejected bot decisions must not move the request"
        );
        assert!(router.is_parked(&req_id), "requester must stay parked");

        // Human approves -> parked waiter resumes with Approved.
        router
            .resolve_by_user(&req_id, true, None)
            .await
            .expect("human approve");
        let outcome = waiter.await.expect("join").expect("outcome");
        assert_eq!(outcome, ApprovalOutcome::Approved);
    }

    #[tokio::test]
    async fn always_escalate_reserves_final_decision_for_user() {
        let dir = tempdir().expect("tempdir");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db");
        let bus = UiEventBus::new();
        let runtime = Arc::new(SessionRuntimeService::new(
            db.clone(),
            bus.clone(),
            may_protocol::session_layout::MayHomePaths::new(dir.path().to_path_buf()),
        ));
        let mut user_waits = runtime.subscribe_user_waits();

        let policy = BotApprovalPolicy {
            ssh: GatePolicy::AlwaysEscalate,
            ..BotApprovalPolicy::default()
        };
        db.create_bot(NewBotRow {
            id: "bot-e",
            agent_id: "calm-birch-fox",
            name: "Escalating Bot",
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: &policy,
        })
        .await
        .expect("bot");

        let router = BotApprovalRouter::new(db.clone(), bus, Arc::new(|_| {}), Arc::new(|_| {}))
            .with_runtime_service(runtime);

        let req_router = router.clone();
        let waiter = tokio::spawn(async move {
            req_router
                .request(
                    "bot-e",
                    "delegate",
                    "swift-pine-wolf",
                    BotApprovalGate::Ssh,
                    "prod-box.internal",
                    None,
                    &ApprovalPause::new(),
                    None,
                )
                .await
        });

        // AlwaysEscalate promotes to a user-facing request at once.
        let wait_event = tokio::time::timeout(std::time::Duration::from_secs(5), user_waits.recv())
            .await
            .expect("UserWait must fire for always_escalate")
            .expect("wait channel open");
        assert_eq!(wait_event.session_id, "bot-e");
        let pending = db.list_bot_approvals("bot-e").await.expect("list");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].status, BotApprovalStatus::Escalated);
        let req_id = pending[0].request_id.clone();

        // The bot never decides a request that is awaiting the user.
        assert!(matches!(
            router
                .decide_by_bot("bot-e", &req_id, BotApprovalDecision::Approve)
                .await
                .expect_err("bot approve on always-escalated request must fail"),
            BotApprovalError::Escalated(_)
        ));

        router
            .resolve_by_user(&req_id, true, None)
            .await
            .expect("human approve");
        let outcome = waiter.await.expect("join").expect("outcome");
        assert_eq!(outcome, ApprovalOutcome::Approved);
    }

    #[tokio::test]
    async fn concurrent_bot_decisions_leave_exactly_one_winner() {
        let dir = tempdir().expect("tempdir");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db");
        let bus = UiEventBus::new();
        db.create_bot(NewBotRow {
            id: "bot-c",
            agent_id: "grand-oak-wren",
            name: "Concurrent Bot",
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: &BotApprovalPolicy::default(),
        })
        .await
        .expect("bot");

        let (approval_tx, approval_rx) = async_channel::unbounded();
        let router = BotApprovalRouter::new(
            db.clone(),
            bus,
            Arc::new(|_| {}),
            Arc::new(move |event| {
                if let BotSseEvent::BotApproval { approval } = event
                    && approval.status == BotApprovalStatus::PendingBot
                {
                    approval_tx.try_send(approval).expect("approval event send");
                }
            }),
        );

        let req_router = router.clone();
        let waiter = tokio::spawn(async move {
            req_router
                .request(
                    "bot-c",
                    "delegate",
                    "swift-pine-wolf",
                    BotApprovalGate::Unsafe,
                    "cargo check",
                    None,
                    &ApprovalPause::new(),
                    None,
                )
                .await
        });

        // The create emit carries the parked request; no DB polling needed.
        let request = tokio::time::timeout(std::time::Duration::from_secs(5), approval_rx.recv())
            .await
            .expect("pending approval must be emitted")
            .expect("approval channel open");
        let req_id = request.request_id;

        // Conflicting concurrent decisions: exactly one transition wins, the
        // loser produces no side effects — `Stale` when its guarded update is
        // lost after reading the same row, `AlreadyResolved` when it is
        // scheduled strictly after the winner.
        let (approved, denied) = tokio::join!(
            router.decide_by_bot("bot-c", &req_id, BotApprovalDecision::Approve),
            router.decide_by_bot(
                "bot-c",
                &req_id,
                BotApprovalDecision::Deny {
                    reason: "conflicting deny".to_string(),
                },
            ),
        );
        let winners = [approved.is_ok(), denied.is_ok()]
            .into_iter()
            .filter(|won| *won)
            .count();
        assert_eq!(winners, 1, "exactly one concurrent decision may win");
        for result in [approved.as_ref(), denied.as_ref()] {
            if let Err(error) = result {
                assert!(
                    matches!(
                        error,
                        BotApprovalError::Stale(_) | BotApprovalError::AlreadyResolved(_)
                    ),
                    "losing decision must report a stale or resolved request: {error}"
                );
            }
        }

        let stored = db
            .get_bot_approval(&req_id)
            .await
            .expect("get")
            .expect("row");
        let outcome = waiter.await.expect("join").expect("outcome");
        match stored.status {
            BotApprovalStatus::Approved => {
                assert!(approved.is_ok());
                assert_eq!(outcome, ApprovalOutcome::Approved);
            }
            BotApprovalStatus::Denied => {
                assert!(denied.is_ok());
                assert!(matches!(outcome, ApprovalOutcome::Denied(_)));
            }
            other => panic!("concurrent decisions must resolve the row, got {other}"),
        }
        // A stale expected status can never move the row again.
        assert!(
            db.update_bot_approval_status(
                &req_id,
                BotApprovalStatus::PendingBot,
                BotApprovalStatus::Escalated,
                None,
            )
            .await
            .expect("cas update")
            .is_none(),
            "the guarded update must reject a stale expected status"
        );
        assert!(!router.is_parked(&req_id));
    }
}
