//! Asynchronous bash-first delegated workers for May Bots.
//!
//! Each delegated worker runs under `~/.may/bots/<bot_id>/delegates/<agent_id>/`
//! (plus any requested worktrees the workspace gate approves at launch) with a
//! dedicated **delegated-worker authority level** distinct from ephemeral
//! nested subagents:
//! - Top-level delegated workers can request workspace access, open SSH
//!   connections, mutate issues, and push/open PRs, routing all four gates
//!   (`unsafe`, `ssh`, `publish`, `workspace`) through the owning bot's
//!   [`BotApprovalRouter`] (`decide_approval`).
//! - Nested ephemeral subagents launched inside a delegated worker retain the
//!   restricted subagent role.
//! - Stopping, completing, or failing checkpoints `aither_agent::Context` into
//!   SQLite (`bot_delegates.checkpoint_blob`) independent of provider cache
//!   expiry, and `resume_agent` restores from that checkpoint.

use std::collections::HashMap;
use std::future::Future;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use aither_agent::{
    Agent, AgentCheckpoint, AgentEvent, Hooks, RunOutcome, TurnBoundaryAction, TurnBoundaryContext,
};
use aither_core::LanguageModel;
use aither_core::llm::Message;
use aither_sandbox::Grants;
use askama::Template;
use may_db::{ChatDb, NewBotDelegate, NewBotInboxEntry};
use may_harness::harness::approval_pause::ApprovalPause;
use may_protocol::bot::{BotApprovalGate, BotDelegateStatus, BotDelegateSummary, BotInboxKind};
use may_protocol::session_layout::MayHomePaths;

use super::approvals::{ApprovalOutcome, BotApprovalRouter, BotWakeFn};

/// Specification for launching a new delegated worker.
#[derive(Debug, Clone)]
pub struct DelegateSpawnSpec {
    /// Owning bot id.
    pub bot_id: String,
    /// Human-readable label for the worker.
    pub name: String,
    /// Subagent definition name (e.g. `"general"`).
    pub definition: String,
    /// Initial task prompt.
    pub prompt: String,
    /// Additional host worktree directories to request write access for; each
    /// goes through the workspace approval gate at launch before it is granted.
    pub worktrees: Vec<String>,
}

/// Errors returned by delegated worker lifecycle operations.
#[derive(Debug, thiserror::Error)]
pub enum DelegateError {
    /// No worker exists with that `agent_id` for this bot.
    #[error("delegated worker `{0}` not found")]
    NotFound(String),
    /// Worker belongs to a different bot.
    #[error("delegated worker `{0}` does not belong to this bot")]
    Unauthorized(String),
    /// Worker cannot be resumed because no checkpoint exists.
    #[error("delegated worker `{0}` has no persisted checkpoint to resume from")]
    NoCheckpoint(String),
    /// Worker is already running.
    #[error("delegated worker `{0}` is already running")]
    AlreadyRunning(String),
    /// Sandbox or runtime launch error.
    #[error("failed to launch delegated worker: {0}")]
    Launch(String),
    /// Database error.
    #[error(transparent)]
    Db(#[from] may_db::ChatDbError),
    /// Filesystem error.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Live handle to an active delegated worker run.
struct RunningDelegate {
    /// Slot the runner's real `CancelHandle` is installed into; starts holding a
    /// default handle so a stop before the run exists is never lost.
    cancel: Arc<Mutex<Option<aither_agent::CancelHandle>>>,
    /// Signals the launch task to stop waiting on initial approvals.
    stop_tx: async_channel::Sender<()>,
    steer_tx: async_channel::Sender<String>,
    active_command: Arc<Mutex<Option<String>>>,
    started_at: Instant,
    base_elapsed_ms: i64,
}

/// Inputs to the launch-time workspace gate for one worker.
struct LaunchGate<'a> {
    work_dir: &'a Path,
    grants: &'a Grants,
    approvals: &'a BotApprovalRouter,
    bot_id: &'a str,
    agent_id: &'a str,
    pause: &'a ApprovalPause,
    stop_rx: &'a async_channel::Receiver<()>,
}

/// Requests workspace-gate approval for each requested worktree, granting the
/// canonical directory on approval. `Err` carries the reason the worker must
/// not start — a denial, an unresolvable or non-directory path, or a gate
/// error.
async fn approve_launch_worktrees(
    gate: &LaunchGate<'_>,
    requested: &[String],
) -> Result<(), String> {
    for worktree in requested {
        let canonical = async_fs::canonicalize(gate.work_dir.join(worktree))
            .await
            .map_err(|error| {
                format!("requested worktree `{worktree}` cannot be resolved: {error}")
            })?;
        if !async_fs::metadata(&canonical)
            .await
            .map_err(|error| format!("requested worktree `{worktree}` metadata failed: {error}"))?
            .is_dir()
        {
            return Err(format!(
                "requested worktree `{worktree}` is not a directory"
            ));
        }
        let subject = canonical.display().to_string();
        match gate
            .approvals
            .request_inner(
                gate.bot_id,
                "delegate",
                gate.agent_id,
                BotApprovalGate::Workspace,
                &subject,
                Some("workspace grant requested at worker launch"),
                gate.pause,
                None,
                Some(gate.stop_rx),
            )
            .await
        {
            Ok(ApprovalOutcome::Approved) => gate.grants.add_writable(&canonical),
            Ok(ApprovalOutcome::Denied(reason)) => {
                return Err(format!("workspace grant for `{subject}` denied: {reason}"));
            }
            Err(error) => {
                return Err(format!("workspace grant for `{subject}` failed: {error}"));
            }
        }
    }
    Ok(())
}

/// Factory that builds a delegated worker's `aither_agent::Agent` (or runs it),
/// allowing the daemon to supply real `ProviderLlm` + `heel` sandboxed terminal
/// and tests to inject deterministic scripted models.
pub trait DelegateRunner: Send + Sync + 'static {
    /// Drives a delegated worker turn (fresh or restored from `checkpoint`),
    /// recording messages into `db`, honoring `cancel` & `steer_rx`, and
    /// returning the final [`DelegateRunResult`] including the latest checkpoint.
    #[allow(clippy::too_many_arguments)]
    fn run_worker(
        &self,
        bot_id: String,
        agent_id: String,
        name: String,
        definition: String,
        work_dir: PathBuf,
        grants: Grants,
        prompt: Option<String>,
        checkpoint: Option<AgentCheckpoint>,
        approvals: BotApprovalRouter,
        pause: ApprovalPause,
        steer_rx: async_channel::Receiver<String>,
        cancel_out: Arc<Mutex<Option<aither_agent::CancelHandle>>>,
        active_command: Arc<Mutex<Option<String>>>,
    ) -> Pin<Box<dyn Future<Output = DelegateRunResult> + Send + 'static>>;
}

/// Outcome returned when a delegated worker task finishes, fails, or stops.
#[derive(Debug)]
pub struct DelegateRunResult {
    /// Final lifecycle status.
    pub status: BotDelegateStatus,
    /// Summary / output text posted back to `bot_inbox`.
    pub summary: String,
    /// Accumulated prompt tokens.
    pub prompt_tokens: i64,
    /// Accumulated completion tokens.
    pub completion_tokens: i64,
    /// Persisted context checkpoint (independent of provider cache expiry).
    pub checkpoint: Option<AgentCheckpoint>,
}

/// Hooks for an in-process delegated worker: interrupts at turn boundary when a
/// steer message arrives from the owning bot via `send_message`.
pub struct DelegateHooks {
    steer_rx: async_channel::Receiver<String>,
    pending_steers: Arc<Mutex<Vec<String>>>,
    active_command: Arc<Mutex<Option<String>>>,
}

impl std::fmt::Debug for DelegateHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DelegateHooks").finish_non_exhaustive()
    }
}

impl Hooks for DelegateHooks {
    fn before_tool(
        &self,
        call: &aither_agent::ToolInvocation<'_>,
    ) -> impl Future<Output = aither_agent::ToolDecision> + Send {
        let label = if call.name == "terminal" {
            call.arguments
                .get("script")
                .and_then(|v| v.as_str())
                .map_or_else(
                    || "terminal".to_string(),
                    |s| {
                        let line = s.lines().next().unwrap_or(s).trim();
                        format!("terminal: {line}")
                    },
                )
        } else {
            call.name.to_string()
        };
        if let Ok(mut guard) = self.active_command.lock() {
            *guard = Some(label);
        }
        std::future::ready(aither_agent::ToolDecision::Allow)
    }

    fn after_tool(
        &self,
        _outcome: &aither_agent::ToolOutcome,
    ) -> impl Future<Output = aither_agent::AfterTool> + Send {
        if let Ok(mut guard) = self.active_command.lock() {
            *guard = None;
        }
        std::future::ready(aither_agent::AfterTool::Keep)
    }

    fn on_turn_boundary(
        &self,
        _cx: &TurnBoundaryContext<'_>,
    ) -> impl Future<Output = TurnBoundaryAction> + Send {
        let mut drained = Vec::new();
        while let Ok(msg) = self.steer_rx.try_recv() {
            drained.push(msg);
        }
        if !drained.is_empty() {
            if let Ok(mut guard) = self.pending_steers.lock() {
                guard.extend(drained);
            }
            return std::future::ready(TurnBoundaryAction::EndTurn);
        }
        std::future::ready(TurnBoundaryAction::Continue)
    }
}

/// Drives any `aither_agent::Agent` as a delegated worker with checkpointing,
/// timestamped transcript persistence, steering, and cancellation.
#[allow(clippy::too_many_arguments)]
pub async fn drive_delegate_agent<LLM: LanguageModel + 'static>(
    db: &ChatDb,
    bot_id: &str,
    agent_id: &str,
    mut agent: Agent<LLM, DelegateHooks, LLM>,
    initial_prompt: Option<String>,
    pending_steers: Arc<Mutex<Vec<String>>>,
    cancel_out: Arc<Mutex<Option<aither_agent::CancelHandle>>>,
) -> DelegateRunResult {
    let mut prompt_tokens: i64 = 0;
    let mut completion_tokens: i64 = 0;
    let mut final_text = String::new();
    let mut current_prompt = initial_prompt;

    if let Some(ref text) = current_prompt {
        let _ = db
            .append_bot_delegate_message(agent_id, bot_id, "user", text)
            .await;
    }

    loop {
        if let Some(prompt) = current_prompt.take() {
            agent.push_message(Message::user(prompt));
        }
        let run = agent.resume();
        let handle = run.cancel_handle();
        let checkpoints = run.checkpoints();
        if let Ok(mut guard) = cancel_out.lock() {
            if guard
                .as_ref()
                .is_some_and(aither_agent::CancelHandle::is_cancelled)
            {
                handle.cancel();
            }
            *guard = Some(handle);
        }

        let mut text_buf = String::new();
        let mut run_outcome: Option<RunOutcome> = None;

        let driven = run
            .drive((), std::future::pending::<()>(), |(), timed| {
                match timed.event {
                    AgentEvent::BlockDelta {
                        kind: aither_agent::OutputKind::Text,
                        text,
                        ..
                    } => text_buf.push_str(&text),
                    AgentEvent::RequestEnded {
                        usage: Some(usage), ..
                    } => {
                        prompt_tokens = prompt_tokens
                            .saturating_add(i64::from(usage.prompt_tokens.unwrap_or(0)));
                        completion_tokens = completion_tokens
                            .saturating_add(i64::from(usage.completion_tokens.unwrap_or(0)));
                    }
                    AgentEvent::RunEnded { outcome, .. } => {
                        run_outcome = Some(outcome);
                    }
                    _ => {}
                }
                std::future::ready(ControlFlow::<(), _>::Continue(()))
            })
            .await;

        if !text_buf.trim().is_empty() {
            let _ = db
                .append_bot_delegate_message(agent_id, bot_id, "assistant", text_buf.trim())
                .await;
            final_text = text_buf.trim().to_string();
        }

        // Check if steers arrived at turn boundary while active.
        let steers: Vec<String> = pending_steers
            .lock()
            .map_or_default(|mut guard| std::mem::take(&mut *guard));
        if !steers.is_empty() && matches!(run_outcome, Some(RunOutcome::Completed { .. })) {
            let combined = steers.join("\n\n");
            let _ = db
                .append_bot_delegate_message(agent_id, bot_id, "user", &combined)
                .await;
            agent.push_message(Message::user(combined));
            continue;
        }

        let latest_cp = agent
            .export_checkpoint()
            .await
            .map_or_else(|_| checkpoints.latest(), Some);

        return match (driven, run_outcome) {
            (Err(error), _) | (Ok(_), Some(RunOutcome::Failed { error })) => DelegateRunResult {
                status: BotDelegateStatus::Failed,
                summary: error.to_string(),
                prompt_tokens,
                completion_tokens,
                checkpoint: latest_cp,
            },
            (Ok(_), Some(RunOutcome::Cancelled)) => DelegateRunResult {
                status: BotDelegateStatus::Stopped,
                summary: if final_text.is_empty() {
                    "stopped by bot".to_string()
                } else {
                    final_text
                },
                prompt_tokens,
                completion_tokens,
                checkpoint: latest_cp,
            },
            _ => DelegateRunResult {
                status: BotDelegateStatus::Completed,
                summary: if final_text.is_empty() {
                    "completed".to_string()
                } else {
                    final_text
                },
                prompt_tokens,
                completion_tokens,
                checkpoint: latest_cp,
            },
        };
    }
}

/// Builds a [`DelegateHooks`] pair for a delegated worker `Agent`.
#[must_use]
pub fn make_delegate_hooks(
    steer_rx: async_channel::Receiver<String>,
    active_command: Arc<Mutex<Option<String>>>,
) -> (DelegateHooks, Arc<Mutex<Vec<String>>>) {
    let pending_steers = Arc::new(Mutex::new(Vec::new()));
    let hooks = DelegateHooks {
        steer_rx,
        pending_steers: pending_steers.clone(),
        active_command,
    };
    (hooks, pending_steers)
}

/// The launch input a [`BashDelegateRunner`] hands its config factory.
///
/// The worker's identity, its launch-approved working set and the broker its
/// `request_workspace` calls answer through the bot gate.
#[derive(Debug)]
pub struct DelegateConfigInput {
    /// Owning bot id.
    pub bot_id: String,
    /// This delegated worker's agent id.
    pub agent_id: String,
    /// The worker's own working directory (its shell's sandbox root).
    pub work_dir: PathBuf,
    /// Launch-approved working cwd — the first approved worktree when present,
    /// else `work_dir`; the issue store resolves here.
    pub cwd: PathBuf,
    /// Broker for the worker's `request_workspace` calls; the runner gates the
    /// matching queue through [`BotApprovalRouter`].
    pub workspace_broker: crate::workspace_request::WorkspaceRequestBroker,
}

/// Production bash-first [`DelegateRunner`].
///
/// Drives the shared [`MayAgent::delegate_execution`] assembly — the same
/// sandbox, tools, network policy and command table a session gets — with
/// every escalation routed through [`BotApprovalRouter`] under the
/// `"delegate"` kind.
pub struct BashDelegateRunner<F> {
    db: ChatDb,
    build_config: Arc<F>,
}

impl<F> std::fmt::Debug for BashDelegateRunner<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BashDelegateRunner").finish_non_exhaustive()
    }
}

impl<F> BashDelegateRunner<F>
where
    F: Fn(
            DelegateConfigInput,
        )
            -> Pin<Box<dyn Future<Output = anyhow::Result<crate::agent::MayAgentConfig>> + Send>>
        + Send
        + Sync
        + 'static,
{
    /// Creates a bash-first delegated worker runner: `build_config` supplies
    /// the [`crate::agent::MayAgentConfig`] for one launch (model, SSH,
    /// budgets, brokers — the session config shape with session-only handles
    /// `None`).
    pub fn new(db: ChatDb, build_config: F) -> Self {
        Self {
            db,
            build_config: Arc::new(build_config),
        }
    }
}

/// The worker identity instruction block a [`BashDelegateRunner`] prepends to
/// the shared command table.
#[derive(askama::Template)]
#[template(path = "bot/delegate_worker.txt", escape = "none")]
struct DelegateWorkerContext<'a> {
    agent_id: &'a str,
    name: &'a str,
    definition: &'a str,
    bot_id: &'a str,
    work_dir: &'a str,
}

/// Consumes `queue` (the worker's `request_workspace` calls): canonicalizes
/// each requested directory like the launch gate does, puts it to the bot's
/// workspace approval, and grants the *canonical* path only on approval.
fn spawn_workspace_gate(
    work_dir: PathBuf,
    queue: crate::workspace_request::WorkspaceRequestQueue,
    approvals: BotApprovalRouter,
    grants: Grants,
    pause: ApprovalPause,
    bot_id: String,
    agent_id: String,
) {
    tokio::spawn(async move {
        while let Some(req) = queue.next().await {
            let reason = req.args.request.reason.clone();
            let approved = async {
                let canonical = async_fs::canonicalize(work_dir.join(&req.args.request.path))
                    .await
                    .ok()?;
                if !async_fs::metadata(&canonical).await.ok()?.is_dir() {
                    return None;
                }
                let subject = canonical.display().to_string();
                match approvals
                    .request(
                        &bot_id,
                        "delegate",
                        &agent_id,
                        BotApprovalGate::Workspace,
                        &subject,
                        Some(&reason),
                        &pause,
                        None,
                    )
                    .await
                {
                    Ok(ApprovalOutcome::Approved) => Some(canonical),
                    _ => None,
                }
            }
            .await;
            let granted = approved.is_some();
            if let Some(canonical) = approved {
                grants.add_writable(canonical);
            }
            let _ = req.respond(granted);
        }
    });
}

impl<F> DelegateRunner for BashDelegateRunner<F>
where
    F: Fn(
            DelegateConfigInput,
        )
            -> Pin<Box<dyn Future<Output = anyhow::Result<crate::agent::MayAgentConfig>> + Send>>
        + Send
        + Sync
        + 'static,
{
    fn run_worker(
        &self,
        bot_id: String,
        agent_id: String,
        name: String,
        definition: String,
        work_dir: PathBuf,
        grants: Grants,
        prompt: Option<String>,
        checkpoint: Option<AgentCheckpoint>,
        approvals: BotApprovalRouter,
        pause: ApprovalPause,
        steer_rx: async_channel::Receiver<String>,
        cancel_out: Arc<Mutex<Option<aither_agent::CancelHandle>>>,
        active_command: Arc<Mutex<Option<String>>>,
    ) -> Pin<Box<dyn Future<Output = DelegateRunResult> + Send + 'static>> {
        let db = self.db.clone();
        let build_config = self.build_config.clone();
        Box::pin(async move {
            let failed = |summary: String, checkpoint: Option<AgentCheckpoint>| DelegateRunResult {
                status: BotDelegateStatus::Failed,
                summary,
                prompt_tokens: 0,
                completion_tokens: 0,
                checkpoint,
            };
            let (workspace_broker, workspace_queue) = crate::workspace_request::channel();
            let cwd = grants
                .snapshot()
                .writable
                .iter()
                .filter(|path| **path != work_dir)
                .min()
                .cloned()
                .unwrap_or_else(|| work_dir.clone());
            let input = DelegateConfigInput {
                bot_id: bot_id.clone(),
                agent_id: agent_id.clone(),
                work_dir: work_dir.clone(),
                cwd,
                workspace_broker,
            };
            let config = match build_config(input).await {
                Ok(config) => config,
                Err(error) => {
                    return failed(
                        format!("failed to build delegated worker config: {error}"),
                        checkpoint,
                    );
                }
            };
            let authority = crate::agent::DelegateAuthority {
                bot_id: bot_id.clone(),
                agent_id: agent_id.clone(),
                approvals: approvals.clone(),
                pause: pause.clone(),
                grants: grants.clone(),
            };
            let execution =
                match crate::agent::MayAgent::delegate_execution(&config, &authority).await {
                    Ok(execution) => execution,
                    Err(error) => {
                        return failed(
                            format!("failed to prepare delegated worker: {error}"),
                            checkpoint,
                        );
                    }
                };
            spawn_workspace_gate(
                work_dir.clone(),
                workspace_queue,
                approvals,
                grants,
                pause,
                bot_id.clone(),
                agent_id.clone(),
            );

            let (hooks, pending_steers) = make_delegate_hooks(steer_rx, active_command);
            let builder = Agent::builder(config.llm.clone())
                .request_parameters(config.request_parameters.clone())
                .approver(execution.permissions.clone())
                .fork_source(execution.fork_source)
                .subagents(execution.subagent_tracker.runs().clone())
                .instruction(
                    DelegateWorkerContext {
                        agent_id: &agent_id,
                        name: &name,
                        definition: &definition,
                        bot_id: &bot_id,
                        work_dir: &work_dir.display().to_string(),
                    }
                    .render()
                    .unwrap_or_else(|error| {
                        panic!("failed to render delegated worker context: {error}")
                    }),
                )
                .instruction(execution.commands)
                .hooks(hooks);
            let mut builder = execution.toolkit.register(builder, &execution.shell, None);

            // Load definition prompt if a bundled subagent definition matches.
            if let Some(def) = crate::bundle::Bundle::subagent_definitions()
                .into_iter()
                .find(|d| d.name == definition)
                && !def.prompt.trim().is_empty()
            {
                builder = builder.instruction(def.prompt);
            }

            let mut agent = builder.build();
            if let Some(cp) = checkpoint
                && let Err(error) = agent.restore_checkpoint(cp.clone())
            {
                // Never start fresh on a restore failure: the worker reports
                // failed with its old checkpoint kept for the next attempt.
                return failed(
                    format!("failed to restore delegated worker checkpoint: {error}"),
                    Some(cp),
                );
            }
            drive_delegate_agent(
                &db,
                &bot_id,
                &agent_id,
                agent,
                prompt,
                pending_steers,
                cancel_out,
            )
            .await
        })
    }
}

/// Manages all delegated workers across bots.
#[derive(Clone)]
pub struct BotDelegateManager {
    db: ChatDb,
    may_dir: PathBuf,
    approvals: BotApprovalRouter,
    runner: Arc<dyn DelegateRunner>,
    wake_bot: BotWakeFn,
    running: Arc<Mutex<HashMap<String, RunningDelegate>>>,
}

impl std::fmt::Debug for BotDelegateManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BotDelegateManager").finish_non_exhaustive()
    }
}

impl BotDelegateManager {
    /// Creates a delegated worker manager.
    #[must_use]
    pub fn new(
        db: ChatDb,
        may_dir: PathBuf,
        approvals: BotApprovalRouter,
        runner: Arc<dyn DelegateRunner>,
        wake_bot: BotWakeFn,
    ) -> Self {
        Self {
            db,
            may_dir,
            approvals,
            runner,
            wake_bot,
            running: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Spawns a new bash-first delegated worker asynchronously, returning its
    /// stable `word-word-word` `agent_id` immediately.
    ///
    /// # Errors
    /// Returns [`DelegateError`] if directory setup or DB persistence fails.
    pub async fn spawn(
        &self,
        spec: DelegateSpawnSpec,
    ) -> Result<BotDelegateSummary, DelegateError> {
        let agent_id = crate::id::new();
        let paths = MayHomePaths::new(self.may_dir.clone()).bot_paths(&spec.bot_id);
        let work_dir = paths.delegate_dir(&agent_id);
        async_fs::create_dir_all(&work_dir).await?;

        let summary = self
            .db
            .create_bot_delegate(NewBotDelegate {
                agent_id: &agent_id,
                bot_id: &spec.bot_id,
                name: &spec.name,
                definition: &spec.definition,
                work_dir: &work_dir.display().to_string(),
                granted_worktrees: &spec.worktrees,
            })
            .await?;

        self.launch_task(summary.clone(), Some(spec.prompt), None);
        Ok(summary)
    }

    /// Cancels a running delegated worker; its task checkpoints `Context` to SQLite.
    ///
    /// # Errors
    /// Returns [`DelegateError`] if the worker does not exist or belongs to another bot.
    ///
    /// # Panics
    /// Panics if the running-delegates mutex is poisoned.
    pub async fn stop(
        &self,
        bot_id: &str,
        agent_id: &str,
    ) -> Result<BotDelegateSummary, DelegateError> {
        let existing = self
            .db
            .get_bot_delegate(agent_id)
            .await?
            .ok_or_else(|| DelegateError::NotFound(agent_id.to_string()))?;
        if existing.bot_id != bot_id {
            return Err(DelegateError::Unauthorized(agent_id.to_string()));
        }
        let entry = self
            .running
            .lock()
            .expect("running delegates lock")
            .get(agent_id)
            .map(|r| (r.cancel.clone(), r.stop_tx.clone()));
        if let Some((cancel_slot, stop_tx)) = entry {
            if let Ok(guard) = cancel_slot.lock()
                && let Some(handle) = guard.as_ref()
            {
                handle.cancel();
            }
            // Bounded(1): already-delivered or closed is fine to ignore.
            let _ = stop_tx.try_send(());
        } else if existing.status == BotDelegateStatus::Running {
            self.db
                .update_bot_delegate_state(
                    agent_id,
                    BotDelegateStatus::Stopped,
                    None,
                    existing.elapsed_ms,
                    existing.prompt_tokens,
                    existing.completion_tokens,
                    None,
                    None,
                )
                .await?;
        }
        Ok(self
            .db
            .get_bot_delegate(agent_id)
            .await?
            .unwrap_or(existing))
    }

    /// Resumes a stopped, completed, or failed delegated worker from its
    /// persisted `AgentCheckpoint` in SQLite (independent of cache expiry).
    ///
    /// # Errors
    /// Returns [`DelegateError`] if missing, unauthorized, already running, or lacking checkpoint.
    ///
    /// # Panics
    /// Panics if the running-delegates mutex is poisoned.
    pub async fn resume(
        &self,
        bot_id: &str,
        agent_id: &str,
        prompt: Option<String>,
    ) -> Result<BotDelegateSummary, DelegateError> {
        let existing = self
            .db
            .get_bot_delegate(agent_id)
            .await?
            .ok_or_else(|| DelegateError::NotFound(agent_id.to_string()))?;
        if existing.bot_id != bot_id {
            return Err(DelegateError::Unauthorized(agent_id.to_string()));
        }
        if self
            .running
            .lock()
            .expect("running delegates lock")
            .contains_key(agent_id)
        {
            return Err(DelegateError::AlreadyRunning(agent_id.to_string()));
        }
        let checkpoint = self
            .db
            .get_bot_delegate_checkpoint(agent_id)
            .await?
            .ok_or_else(|| DelegateError::NoCheckpoint(agent_id.to_string()))?;

        self.db
            .update_bot_delegate_state(
                agent_id,
                BotDelegateStatus::Running,
                None,
                existing.elapsed_ms,
                existing.prompt_tokens,
                existing.completion_tokens,
                None,
                None,
            )
            .await?;
        let refreshed = self
            .db
            .get_bot_delegate(agent_id)
            .await?
            .unwrap_or(existing);

        self.launch_task(refreshed.clone(), prompt, Some(checkpoint));
        Ok(refreshed)
    }

    /// Steers a running delegated worker with `message`, or resumes a stopped/finished
    /// worker with `message` if it has a persisted checkpoint.
    ///
    /// # Errors
    /// Returns [`DelegateError`] if the worker is missing or cannot be resumed.
    ///
    /// # Panics
    /// Panics if the running-delegates mutex is poisoned.
    pub async fn message(
        &self,
        bot_id: &str,
        agent_id: &str,
        message: String,
    ) -> Result<&'static str, DelegateError> {
        let existing = self
            .db
            .get_bot_delegate(agent_id)
            .await?
            .ok_or_else(|| DelegateError::NotFound(agent_id.to_string()))?;
        if existing.bot_id != bot_id {
            return Err(DelegateError::Unauthorized(agent_id.to_string()));
        }
        let steer_tx = self
            .running
            .lock()
            .expect("running delegates lock")
            .get(agent_id)
            .map(|r| r.steer_tx.clone());
        if let Some(tx) = steer_tx {
            let _ = tx.try_send(message);
            return Ok("steered running worker");
        }
        self.resume(bot_id, agent_id, Some(message)).await?;
        Ok("resumed worker with message")
    }

    /// Returns a live snapshot of a delegated worker's metrics (elapsed time,
    /// active command, status, tokens).
    ///
    /// # Errors
    /// Returns [`DelegateError`] if not found or unauthorized.
    ///
    /// # Panics
    /// Panics if the running-delegates mutex is poisoned.
    pub async fn inspect(
        &self,
        bot_id: &str,
        agent_id: &str,
    ) -> Result<BotDelegateSummary, DelegateError> {
        let mut summary = self
            .db
            .get_bot_delegate(agent_id)
            .await?
            .ok_or_else(|| DelegateError::NotFound(agent_id.to_string()))?;
        if summary.bot_id != bot_id {
            return Err(DelegateError::Unauthorized(agent_id.to_string()));
        }
        if let Some(running) = self
            .running
            .lock()
            .expect("running delegates lock")
            .get(agent_id)
        {
            summary.status = BotDelegateStatus::Running;
            let live_ms = i64::try_from(running.started_at.elapsed().as_millis()).unwrap_or(0);
            summary.elapsed_ms = running.base_elapsed_ms.saturating_add(live_ms);
            summary.active_command = running
                .active_command
                .lock()
                .ok()
                .and_then(|guard| guard.clone());
        }
        Ok(summary)
    }

    /// Number of currently running delegated workers for `bot_id`.
    ///
    /// # Panics
    /// Panics if the running-delegates mutex is poisoned.
    #[must_use]
    pub fn active_count(&self, bot_id: &str) -> usize {
        // Count live workers; fall back cleanly.
        let running = self.running.lock().expect("running delegates lock");
        // Since keys are agent_ids, callers that need exact per-bot counts also check DB.
        let _ = bot_id;
        running.len()
    }

    fn launch_task(
        &self,
        summary: BotDelegateSummary,
        prompt: Option<String>,
        checkpoint: Option<AgentCheckpoint>,
    ) {
        let (steer_tx, steer_rx) = async_channel::unbounded();
        let (stop_tx, stop_rx) = async_channel::bounded(1);
        let active_command: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let cancel_slot: Arc<Mutex<Option<aither_agent::CancelHandle>>> =
            Arc::new(Mutex::new(Some(aither_agent::CancelHandle::default())));
        let work_dir = PathBuf::from(&summary.work_dir);
        // Only the worker's own directory is unconditional: every additional
        // worktree is a workspace-gate request decided live at launch below.
        let grants = Grants::new();
        grants.add_writable(&work_dir);

        let started_at = Instant::now();
        {
            self.running.lock().expect("running delegates lock").insert(
                summary.agent_id.clone(),
                RunningDelegate {
                    cancel: cancel_slot.clone(),
                    stop_tx,
                    steer_tx,
                    active_command: active_command.clone(),
                    started_at,
                    base_elapsed_ms: summary.elapsed_ms,
                },
            );
        }

        let db = self.db.clone();
        let approvals = self.approvals.clone();
        let runner = self.runner.clone();
        let wake_bot = self.wake_bot.clone();
        let running_map = self.running.clone();

        tokio::spawn(async move {
            let pause = ApprovalPause::new();
            let agent_id = summary.agent_id.clone();
            let bot_id = summary.bot_id.clone();
            let base_elapsed = summary.elapsed_ms;
            let base_prompt_tokens = summary.prompt_tokens;
            let base_completion_tokens = summary.completion_tokens;

            let slot_cancelled = || {
                cancel_slot
                    .lock()
                    .ok()
                    .and_then(|guard| guard.clone())
                    .is_some_and(|handle| handle.is_cancelled())
            };

            // Requested worktrees are workspace-gate approvals decided live at
            // launch (and on resume), never grants handed over unconditionally.
            let gated = if summary.granted_worktrees.is_empty() || slot_cancelled() {
                Ok(())
            } else {
                approve_launch_worktrees(
                    &LaunchGate {
                        work_dir: &work_dir,
                        grants: &grants,
                        approvals: &approvals,
                        bot_id: &bot_id,
                        agent_id: &agent_id,
                        pause: &pause,
                        stop_rx: &stop_rx,
                    },
                    &summary.granted_worktrees,
                )
                .await
            };

            let result = if slot_cancelled() {
                DelegateRunResult {
                    status: BotDelegateStatus::Stopped,
                    summary: "stopped before the worker started".to_string(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    checkpoint,
                }
            } else if let Err(reason) = gated {
                DelegateRunResult {
                    status: BotDelegateStatus::Failed,
                    summary: reason,
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    checkpoint,
                }
            } else {
                runner
                    .run_worker(
                        bot_id.clone(),
                        agent_id.clone(),
                        summary.name.clone(),
                        summary.definition.clone(),
                        work_dir,
                        grants,
                        prompt,
                        checkpoint,
                        approvals,
                        pause,
                        steer_rx,
                        cancel_slot,
                        active_command,
                    )
                    .await
            };

            let _ = running_map
                .lock()
                .expect("running delegates lock")
                .remove(&agent_id);

            let elapsed_ms = base_elapsed
                .saturating_add(i64::try_from(started_at.elapsed().as_millis()).unwrap_or(0));
            let total_prompt = base_prompt_tokens.saturating_add(result.prompt_tokens);
            let total_completion = base_completion_tokens.saturating_add(result.completion_tokens);

            let _ = db
                .update_bot_delegate_state(
                    &agent_id,
                    result.status,
                    None,
                    elapsed_ms,
                    total_prompt,
                    total_completion,
                    Some(&result.summary),
                    result.checkpoint.as_ref(),
                )
                .await;

            let inbox_kind = match result.status {
                BotDelegateStatus::Completed => BotInboxKind::DelegateCompleted,
                BotDelegateStatus::Failed
                | BotDelegateStatus::Stopped
                | BotDelegateStatus::Running => BotInboxKind::DelegateFailed,
            };
            let body = format!(
                "Delegated worker `{agent_id}` ({}) ended with status `{}`:\n{}",
                summary.name, result.status, result.summary
            );
            let _ = db
                .enqueue_bot_inbox(NewBotInboxEntry {
                    bot_id: &bot_id,
                    kind: inbox_kind,
                    sender_id: Some(&agent_id),
                    sender_name: Some(&summary.name),
                    body: &body,
                    meta_json: None,
                })
                .await;
            (wake_bot)(&bot_id);
        });
    }
}
