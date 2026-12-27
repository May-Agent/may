#![allow(
    clippy::disallowed_methods,
    reason = "test fixture module sets up temporary directories synchronously"
)]
//! Delegated-worker execution: a [`BashDelegateRunner`] worker built through
//! [`MayAgent::delegate_execution`] gets the session's own shell, command
//! table and permission plumbing, with every escalation (`unsafe`, `ssh`,
//! `publish`, `workspace`) put to the owning bot's approval router instead of
//! a user.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aither_core::llm::ApprovalRequest;

use super::compact_tool_tests::{ScriptedModel, Step, config_for, terminal};
use super::idle_compaction_tests::SessionParts;
use super::may::{
    DelegateAuthority, DelegateExecution, MayAgent, MayAgentConfig, MayAgentSessionInput,
};
use crate::bot::{BashDelegateRunner, BotApprovalRouter, DelegateConfigInput, DelegateRunner};
use crate::config::{ApprovalPolicy, ContextConfig, MayConfig};
use may_harness::harness::approval_pause::ApprovalPause;
use may_protocol::bot::{
    BotApprovalDecision, BotApprovalGate, BotApprovalStatus, BotDelegateStatus,
};

const BOT_ID: &str = "bot-a";
const AGENT_ID: &str = "worker-amber-one";

type ConfigFactory = dyn Fn(DelegateConfigInput) -> Pin<Box<dyn Future<Output = anyhow::Result<MayAgentConfig>> + Send>>
    + Send
    + Sync;

/// The shared handles the worker factory closure captures: everything a
/// session-scoped [`MayAgentConfig`] needs that is not per-worker.
struct WorldHandles {
    parts: Arc<SessionParts>,
    may_config: MayConfig,
    live: Arc<arc_swap::ArcSwap<MayConfig>>,
}

impl WorldHandles {
    /// The `MayAgentConfig` the worker factory resolves for `input`: a session
    /// config with session-only brokers absent and the worker id standing in
    /// for the session id.
    async fn build_config(&self, input: DelegateConfigInput) -> anyhow::Result<MayAgentConfig> {
        let session_input = self.parts.input().await;
        Ok(Box::pin(MayAgent::session_config(
            &self.may_config,
            MayAgentSessionInput {
                sandbox_dir: input.work_dir.clone(),
                cwd: input.cwd.clone(),
                session_id: crate::session::SessionId::from_string(input.agent_id.clone()),
                workspace_request_broker: input.workspace_broker,
                permission_approver: Some(
                    crate::agent::PermissionApprover::new()
                        .for_session(input.agent_id.clone())
                        .without_interactive_approval("delegated worker"),
                ),
                live_config: Some(self.live.clone()),
                memory_off: true,
                ..session_input
            },
        ))
        .await?)
    }
}

/// A scripted-model world a delegated worker runs in: temporary may dir, real
/// db, jobserver and tool fixtures through [`SessionParts`].
struct DelegateWorld {
    _temp: tempfile::TempDir,
    handles: WorldHandles,
    model: ScriptedModel,
    db: crate::db::ChatDb,
    approvals: BotApprovalRouter,
    pause: ApprovalPause,
    work_dir: PathBuf,
    /// A directory outside the worker's grants it may request access to.
    outside: PathBuf,
    /// A second directory outside the grants.
    elsewhere: PathBuf,
}

impl DelegateWorld {
    async fn new(script: fn(usize) -> Step) -> Self {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let parts = Arc::new(SessionParts::new(temp.path().join("session-parts")).await);
        let model = ScriptedModel::spawn(script).await;
        let may_config = config_for(&model, ContextConfig::default());
        let live = Arc::new(arc_swap::ArcSwap::from_pointee(may_config.clone()));
        let db = parts.db.clone();
        let ui_event_bus = crate::ui_event_bus::UiEventBus::new();
        let approvals = BotApprovalRouter::new(
            db.clone(),
            ui_event_bus,
            Arc::new(|_bot_id| {}),
            Arc::new(|_event| {}),
        );
        let policy = may_protocol::bot::BotApprovalPolicy::default();
        db.create_bot(may_db::NewBotRow {
            id: BOT_ID,
            agent_id: "bot-agent",
            name: "Bot A",
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: &policy,
        })
        .await
        .expect("create bot");
        let work_dir = temp.path().join("worker");
        std::fs::create_dir_all(&work_dir).expect("create work dir");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).expect("create outside dir");
        let elsewhere = temp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("create elsewhere dir");
        Self {
            _temp: temp,
            handles: WorldHandles {
                parts,
                may_config,
                live,
            },
            model,
            db,
            approvals,
            pause: ApprovalPause::new(),
            work_dir,
            outside,
            elsewhere,
        }
    }

    fn input(&self) -> DelegateConfigInput {
        let (workspace_broker, _queue) = crate::workspace_request::channel();
        DelegateConfigInput {
            bot_id: BOT_ID.to_string(),
            agent_id: AGENT_ID.to_string(),
            work_dir: self.work_dir.clone(),
            cwd: self.work_dir.clone(),
            workspace_broker,
        }
    }

    fn authority(&self, grants: aither_sandbox::Grants) -> DelegateAuthority {
        DelegateAuthority {
            bot_id: BOT_ID.to_string(),
            agent_id: AGENT_ID.to_string(),
            approvals: self.approvals.clone(),
            pause: self.pause.clone(),
            grants,
        }
    }

    fn runner(&self) -> BashDelegateRunner<Box<ConfigFactory>> {
        let handles = Arc::new(WorldHandles {
            parts: self.handles.parts.clone(),
            may_config: self.handles.may_config.clone(),
            live: self.handles.live.clone(),
        });
        BashDelegateRunner::new(
            self.db.clone(),
            Box::new(move |input| {
                let handles = handles.clone();
                Box::pin(async move { handles.build_config(input).await })
            }),
        )
    }
}

fn grant_fixture(work_dir: &Path) -> aither_sandbox::Grants {
    let grants = aither_sandbox::Grants::new();
    grants.add_readable(work_dir.to_path_buf());
    grants.add_writable(work_dir.to_path_buf());
    grants
}

/// Runs one worker to completion under `grants` with `checkpoint` restored.
async fn run_worker(
    work_dir: PathBuf,
    approvals: BotApprovalRouter,
    pause: ApprovalPause,
    runner: &BashDelegateRunner<Box<ConfigFactory>>,
    grants: aither_sandbox::Grants,
    checkpoint: Option<aither_agent::AgentCheckpoint>,
) -> crate::bot::DelegateRunResult {
    let (_steer_tx, steer_rx) = async_channel::unbounded();
    runner
        .run_worker(
            BOT_ID.to_string(),
            AGENT_ID.to_string(),
            "Worker".to_string(),
            "general".to_string(),
            work_dir,
            grants,
            Some("Run the scripted steps.".to_string()),
            checkpoint,
            approvals,
            pause,
            steer_rx,
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
        )
        .await
}

/// Waits for `condition` to turn true, polling every 25ms up to 10s.
async fn wait_until<Fut: Future<Output = bool>>(what: &str, mut condition: impl FnMut() -> Fut) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if condition().await {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// The `role: tool` message contents in request `body`, in order — the
/// outputs the scripted commands actually returned to the model.
fn tool_outputs(body: &str) -> Vec<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value.get("messages")?.as_array().cloned())
        .map_or_else(Vec::new, |messages| {
            messages
                .iter()
                .filter(|message| message.get("role").and_then(|r| r.as_str()) == Some("tool"))
                .filter_map(|message| {
                    message
                        .get("content")
                        .and_then(|content| content.as_str())
                        .map(str::to_string)
                })
                .collect()
        })
}

fn run_models(index: usize) -> Step {
    match index {
        0 => terminal("models"),
        _ => Step::Text("done"),
    }
}

/// A delegated worker's agent runs the shared session assembly: the `models`
/// command the session registers answers inside its sandboxed shell, and the
/// scripted model sees its output as a `role: tool` message on the next
/// request.
#[tokio::test]
async fn delegate_execution_runs_the_registered_models_command() {
    let world = DelegateWorld::new(run_models).await;
    world
        .db
        .create_bot_delegate(may_db::NewBotDelegate {
            agent_id: AGENT_ID,
            bot_id: BOT_ID,
            name: "Worker",
            definition: "general",
            work_dir: &world.work_dir.display().to_string(),
            granted_worktrees: &[],
        })
        .await
        .expect("create delegate");
    let runner = world.runner();
    let result = run_worker(
        world.work_dir.clone(),
        world.approvals.clone(),
        world.pause.clone(),
        &runner,
        grant_fixture(&world.work_dir),
        None,
    )
    .await;

    assert_eq!(
        result.status,
        BotDelegateStatus::Completed,
        "{}",
        result.summary
    );
    let requests = world.model.requests().await;
    let outputs = requests
        .get(1)
        .map_or_else(Vec::new, |body| tool_outputs(body));
    assert!(
        outputs
            .iter()
            .any(|output| output.contains("session-model")),
        "the models output reached the model as a tool result: {outputs:?}"
    );
    assert!(
        world
            .db
            .get_session(AGENT_ID)
            .await
            .expect("session lookup")
            .is_none(),
        "a worker never creates a session row"
    );
}

/// A `request_workspace` call lands in the bot's approval ledger under
/// `delegate` + the worker id with the `workspace` gate; a denial widens no
/// grants, an approval grants exactly the canonicalized directory.
#[tokio::test]
async fn delegate_execution_workspace_requests_route_through_the_bot_gate() {
    fn steps(index: usize) -> Step {
        match index {
            0 => terminal("request_workspace ../outside --reason need-repo"),
            1 => terminal("request_workspace ../elsewhere --reason peek"),
            _ => Step::Text("done"),
        }
    }
    let world = DelegateWorld::new(steps).await;
    world
        .db
        .create_bot_delegate(may_db::NewBotDelegate {
            agent_id: AGENT_ID,
            bot_id: BOT_ID,
            name: "Worker",
            definition: "general",
            work_dir: &world.work_dir.display().to_string(),
            granted_worktrees: &[],
        })
        .await
        .expect("create delegate");
    let grants = grant_fixture(&world.work_dir);
    let runner = world.runner();
    let run = tokio::spawn({
        let runner = std::sync::Arc::new(runner);
        let work_dir = world.work_dir.clone();
        let approvals = world.approvals.clone();
        let pause = world.pause.clone();
        let grants = grants.clone();
        async move { run_worker(work_dir, approvals, pause, runner.as_ref(), grants, None).await }
    });

    // Denied request: parked, recorded under the worker's identity.
    wait_until("workspace approval", || async {
        world
            .db
            .list_bot_approvals(BOT_ID)
            .await
            .expect("approvals")
            .iter()
            .any(|item| item.status == BotApprovalStatus::PendingBot)
    })
    .await;
    let items = world
        .db
        .list_bot_approvals(BOT_ID)
        .await
        .expect("approvals");
    let pending = items
        .iter()
        .find(|item| item.status == BotApprovalStatus::PendingBot)
        .expect("a pending workspace approval");
    assert_eq!(pending.requester_kind, "delegate");
    assert_eq!(pending.requester_id, AGENT_ID);
    assert_eq!(pending.gate, BotApprovalGate::Workspace);
    let canonical_outside = async_fs::canonicalize(&world.outside)
        .await
        .expect("canonical outside");
    assert_eq!(pending.subject, canonical_outside.display().to_string());
    world
        .approvals
        .decide_by_bot(
            BOT_ID,
            &pending.request_id,
            BotApprovalDecision::Deny {
                reason: "not this one".to_string(),
            },
        )
        .await
        .expect("deny");

    // Approved request: the canonical path lands in the launch grants.
    wait_until("second workspace approval", || async {
        world
            .db
            .list_bot_approvals(BOT_ID)
            .await
            .expect("approvals")
            .iter()
            .filter(|item| item.status == BotApprovalStatus::PendingBot)
            .count()
            == 1
    })
    .await;
    let items = world
        .db
        .list_bot_approvals(BOT_ID)
        .await
        .expect("approvals");
    let second = items
        .iter()
        .find(|item| item.status == BotApprovalStatus::PendingBot)
        .expect("second pending");
    assert_eq!(second.gate, BotApprovalGate::Workspace);
    world
        .approvals
        .decide_by_bot(BOT_ID, &second.request_id, BotApprovalDecision::Approve)
        .await
        .expect("approve");

    let result = run.await.expect("run joins");
    assert_eq!(
        result.status,
        BotDelegateStatus::Completed,
        "{}",
        result.summary
    );
    let canonical_elsewhere = async_fs::canonicalize(&world.elsewhere)
        .await
        .expect("canonical");
    assert!(
        grants
            .snapshot()
            .writable
            .iter()
            .any(|path| path == &canonical_elsewhere),
        "the approved canonical path was granted"
    );
    assert!(
        !grants
            .snapshot()
            .writable
            .iter()
            .any(|path| path == &canonical_outside),
        "a denied request widens nothing"
    );
}

/// A `delegate`-routed `issue create` goes through the registered publish
/// gate: the request parks on the bot's ledger under the `publish` gate and
/// the bot's denial is what the model sees — no user prompt, no publication.
#[tokio::test]
async fn delegate_execution_issue_create_asks_the_bot_to_publish() {
    fn steps(index: usize) -> Step {
        match index {
            0 => terminal("issue create feature 'ship it' --body trace"),
            _ => Step::Text("done"),
        }
    }
    let mut world = DelegateWorld::new(steps).await;
    world.handles.may_config.issue_approval.feature = ApprovalPolicy::Required;
    world
        .handles
        .live
        .store(Arc::new(world.handles.may_config.clone()));
    world
        .db
        .create_bot_delegate(may_db::NewBotDelegate {
            agent_id: AGENT_ID,
            bot_id: BOT_ID,
            name: "Worker",
            definition: "general",
            work_dir: &world.work_dir.display().to_string(),
            granted_worktrees: &[],
        })
        .await
        .expect("create delegate");
    let runner = world.runner();
    let run = tokio::spawn({
        let runner = std::sync::Arc::new(runner);
        let work_dir = world.work_dir.clone();
        let grants = grant_fixture(&work_dir);
        let approvals = world.approvals.clone();
        let pause = world.pause.clone();
        async move { run_worker(work_dir, approvals, pause, runner.as_ref(), grants, None).await }
    });
    wait_until("publish approval row", || async {
        world
            .db
            .list_bot_approvals(BOT_ID)
            .await
            .expect("approvals")
            .iter()
            .any(|item| item.status == BotApprovalStatus::PendingBot)
    })
    .await;
    let items = world
        .db
        .list_bot_approvals(BOT_ID)
        .await
        .expect("approvals");
    let pending = items
        .iter()
        .find(|item| item.status == BotApprovalStatus::PendingBot)
        .expect("a pending publish approval");
    assert_eq!(pending.gate, BotApprovalGate::Publish);
    assert_eq!(pending.requester_kind, "delegate");
    assert_eq!(pending.requester_id, AGENT_ID);
    world
        .approvals
        .decide_by_bot(
            BOT_ID,
            &pending.request_id,
            BotApprovalDecision::Deny {
                reason: "not yet".to_string(),
            },
        )
        .await
        .expect("deny");
    let result = run.await.expect("run joins");
    assert_eq!(
        result.status,
        BotDelegateStatus::Completed,
        "{}",
        result.summary
    );
    let requests = world.model.requests().await;
    let outputs = requests
        .get(1)
        .map_or_else(Vec::new, |body| tool_outputs(body));
    assert!(
        outputs
            .iter()
            .any(|output| output.contains("Not published")),
        "the bot's denial reached the model: {outputs:?}"
    );
}

/// A confined or orphaned subagent of a delegated worker: `ssh` is refused
/// outright (no ledger row), `unsafe` waits on the parent first and then on
/// the bot under the worker's `delegate` identity — never on an unbound user
/// prompt — and a child with no parent gets no authorization at all.
#[tokio::test]
async fn delegate_execution_child_escalations_route_through_the_bot_gate() {
    use aither_core::llm::{AgentIdentity, Approver, CallIdentity, SubagentIdentity, ToolCallId};

    let world = DelegateWorld::new(|_| Step::Text("done")).await;
    let grants = grant_fixture(&world.work_dir);
    let authority = world.authority(grants);
    let config = world
        .handles
        .build_config(world.input())
        .await
        .expect("config");
    let execution = MayAgent::delegate_execution(&config, &authority)
        .await
        .expect("execution");
    let child = execution.permissions.for_subagent();
    let parent_call = CallIdentity::new(ToolCallId::new("call-parent"), AgentIdentity::Main);
    let child_call = CallIdentity::new(
        ToolCallId::new("call-child-1"),
        AgentIdentity::Subagent(SubagentIdentity::new("child", Some(parent_call.clone()))),
    );

    // A child's ssh request is denied outright and records no approval row.
    let denied = child
        .approve(
            ApprovalRequest::new(aither_core::llm::ApprovalKind::new("ssh"), "echo hi")
                .with_reason("ssh://remote")
                .with_call(child_call.clone()),
        )
        .await
        .expect("ssh answers");
    assert!(matches!(denied, aither_core::llm::Approval::Denied { .. }));
    assert!(
        world
            .db
            .list_bot_approvals(BOT_ID)
            .await
            .expect("approvals")
            .is_empty(),
        "a denied ssh request records nothing"
    );

    // A child's unsafe request parks on the parent first: the parent's
    // approval forwards it to the bot gate under the worker's identity.
    let ask = tokio::spawn({
        let child = child.clone();
        let child_call = child_call.clone();
        async move {
            child
                .approve(
                    ApprovalRequest::new(
                        aither_core::llm::ApprovalKind::new("unsandboxed"),
                        "rm -rf /tmp/nope",
                    )
                    .with_reason("script")
                    .with_call(child_call),
                )
                .await
        }
    });
    wait_until("parent approval pending", || async {
        execution
            .permissions
            .child_approvals()
            .pending_for(&parent_call)
            .is_some()
    })
    .await;
    let pending = execution
        .permissions
        .child_approvals()
        .pending_for(&parent_call)
        .expect("the child request parked on the parent");
    assert_eq!(pending.child_name(), "child");
    // The real parent decides: approved, so the request reaches the bot.
    assert!(
        execution
            .permissions
            .child_approvals()
            .decide(
                pending.id(),
                parent_call.agent(),
                aither_core::llm::Approval::Approved,
            )
            .is_none(),
        "the parent's decision went through"
    );
    wait_until("unsafe approval row", || async {
        world
            .db
            .list_bot_approvals(BOT_ID)
            .await
            .expect("approvals")
            .iter()
            .any(|item| item.status == BotApprovalStatus::PendingBot)
    })
    .await;
    let items = world
        .db
        .list_bot_approvals(BOT_ID)
        .await
        .expect("approvals");
    let pending = items
        .iter()
        .find(|item| item.status == BotApprovalStatus::PendingBot)
        .expect("pending unsafe request");
    assert_eq!(pending.gate, BotApprovalGate::Unsafe);
    assert_eq!(pending.requester_kind, "delegate");
    assert_eq!(pending.requester_id, AGENT_ID);
    assert_eq!(pending.subject, "rm -rf /tmp/nope");
    world
        .approvals
        .decide_by_bot(
            BOT_ID,
            &pending.request_id,
            BotApprovalDecision::Deny {
                reason: "no".to_string(),
            },
        )
        .await
        .expect("deny");
    let outcome = ask.await.expect("child ask joins").expect("child answered");
    assert!(matches!(outcome, aither_core::llm::Approval::Denied { .. }));

    // A child that names no parent is denied outright — it neither reaches
    // the bot nor any user.
    let orphan = child
        .approve(
            ApprovalRequest::new(aither_core::llm::ApprovalKind::new("unsandboxed"), "whoami")
                .with_reason("script")
                .with_call(CallIdentity::new(
                    ToolCallId::new("call-orphan"),
                    AgentIdentity::Subagent(SubagentIdentity::new("orphan", None)),
                )),
        )
        .await
        .expect("orphan answers");
    assert!(matches!(orphan, aither_core::llm::Approval::Denied { .. }));
    assert!(
        world
            .db
            .list_bot_approvals(BOT_ID)
            .await
            .expect("approvals")
            .iter()
            .all(|item| item.status != BotApprovalStatus::PendingBot),
        "an orphaned child parks nothing on the bot"
    );
}

/// Profile-attached SSH servers survive into the worker's shell: the launcher
/// resolves them exactly as a session does.
#[tokio::test]
async fn delegate_execution_attaches_the_profile_ssh_servers() {
    let world = DelegateWorld::new(|_| Step::Text("done")).await;
    world
        .db
        .set_profile_remote_servers("worker-profile", &["remote".to_string()])
        .await
        .expect("attach ssh");
    let mut may_config = world.handles.may_config.clone();
    may_config.ssh_servers = vec![crate::config::SshServerConfig {
        name: "remote".to_string(),
        target: "ssh://nobody@127.0.0.1:1".to_string(),
        platform: crate::config::SshPlatformConfig {
            os: "Linux".to_string(),
            arch: "x86_64".to_string(),
        },
    }];
    let input = world.input();
    let session_input = world.handles.parts.input().await;
    let config = MayAgent::session_config(
        &may_config,
        MayAgentSessionInput {
            sandbox_dir: input.work_dir.clone(),
            cwd: input.cwd.clone(),
            session_id: crate::session::SessionId::from_string(AGENT_ID),
            workspace_request_broker: input.workspace_broker,
            profile_id: Some("worker-profile".to_string()),
            permission_approver: Some(
                crate::agent::PermissionApprover::new()
                    .for_session(AGENT_ID.to_string())
                    .without_interactive_approval("delegated worker"),
            ),
            live_config: Some(world.handles.live.clone()),
            memory_off: true,
            ..session_input
        },
    )
    .await
    .expect("config");
    let execution: DelegateExecution =
        MayAgent::delegate_execution(&config, &world.authority(grant_fixture(&world.work_dir)))
            .await
            .expect("execution");
    let servers = execution.shell.shell_sessions().ssh_servers();
    assert_eq!(servers.len(), 1, "the attached server is served");
    assert_eq!(servers[0].name, "remote");
}
