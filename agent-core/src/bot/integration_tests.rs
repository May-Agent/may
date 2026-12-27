//! End-to-end integration tests for May Bot (`May-Agent/may#1310`).

use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aither_core::llm::model::{Parameters, Profile};
use aither_core::llm::{Classify, Event, Failure, LLMRequest, LanguageModel, ToolCall};
use futures_lite::{Stream, StreamExt};
use may_db::{ChatDb, NewBotInboxEntry};
use may_harness::harness::approval_pause::ApprovalPause;
use may_protocol::bot::{
    BotApprovalDecision, BotApprovalGate, BotApprovalItem, BotApprovalPolicy, BotApprovalStatus,
    BotDelegateStatus, BotInboxKind, BotSseEvent, CreateBotRequest, GatePolicy, UpdateBotRequest,
};
use may_repo_search::backend::testing::MemoryCollections;

use crate::agent_link::{AgentDirectory, AgentMessaging, CacheLifetimes, ForkHosts};
use crate::bot::runner::BotModelFuture;
use crate::bot::{
    ApprovalOutcome, BotMemoryError, BotModelFactory, BotService, BotServiceDeps, CuratorFactory,
    CuratorSession, DelegateRunResult, DelegateRunner, NoopDelegateRunner, NoopSessionBridge,
    SessionBridge, bot_native_tool_names,
};
use crate::session::{MayHomePaths, SessionRuntimeService};
use crate::sleep::SleepState;
use crate::task_wake::SessionPrompts;
use crate::ui_event_bus::UiEventBus;

#[derive(Debug)]
struct TestLlmError;
impl std::fmt::Display for TestLlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("test llm error")
    }
}
impl std::error::Error for TestLlmError {}
impl Classify for TestLlmError {
    fn failure(&self) -> Failure {
        Failure::permanent()
    }
}

type ScriptedTurns = VecDeque<Result<Vec<Event>, TestLlmError>>;
type TurnGate = Arc<Mutex<Option<(usize, Arc<async_lock::Mutex<()>>)>>>;

#[derive(Clone)]
struct ScriptedBotLlm {
    script: Arc<Mutex<ScriptedTurns>>,
    requests: Arc<Mutex<Vec<LLMRequest>>>,
    entered: async_channel::Sender<()>,
    entered_rx: async_channel::Receiver<()>,
    /// `(turn_index, gate)`: that turn's response stream waits on the lock.
    gate: TurnGate,
}

impl ScriptedBotLlm {
    fn new(turns: Vec<Vec<Event>>) -> (Self, Arc<Mutex<Vec<LLMRequest>>>) {
        Self::new_fallible(turns.into_iter().map(Ok).collect())
    }

    /// Script whose entries may fail: an `Err` turn aborts the run mid-batch,
    /// leaving the journaled batch active — the interruption a recovery test
    /// needs without touching the model pipeline.
    fn new_fallible(
        turns: Vec<Result<Vec<Event>, TestLlmError>>,
    ) -> (Self, Arc<Mutex<Vec<LLMRequest>>>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (entered, entered_rx) = async_channel::unbounded();
        let llm = Self {
            script: Arc::new(Mutex::new(ScriptedTurns::from(turns))),
            requests: requests.clone(),
            entered,
            entered_rx,
            gate: Arc::new(Mutex::new(None)),
        };
        (llm, requests)
    }

    /// Notified once per `respond` call — bounded waits on actual model
    /// entry (and negative waits that no further call arrived).
    fn entered_rx(&self) -> async_channel::Receiver<()> {
        self.entered_rx.clone()
    }

    /// Delays turn `n`'s response *stream* until `gate` can be locked — the
    /// request itself is already recorded, so a test can inject work into a
    /// deterministic gap before the turn's events flow.
    fn gate_turn(&self, n: usize, gate: Arc<async_lock::Mutex<()>>) {
        *self.gate.lock().expect("gate") = Some((n, gate));
    }
}

impl LanguageModel for ScriptedBotLlm {
    type Error = TestLlmError;

    fn respond(
        &self,
        request: LLMRequest,
    ) -> impl Stream<Item = Result<Event, Self::Error>> + Send {
        self.requests.lock().expect("requests").push(request);
        let _ = self.entered.try_send(());
        let turn_n = self.requests.lock().expect("requests").len();
        let gate = self
            .gate
            .lock()
            .expect("gate")
            .as_ref()
            .and_then(|(n, gate)| (*n == turn_n).then(|| gate.clone()));
        let next = self.script.lock().expect("script").pop_front();
        let items: Vec<Result<Event, TestLlmError>> = match next {
            Some(Ok(events)) => events.into_iter().map(Ok).collect(),
            Some(Err(_)) => vec![Err(TestLlmError)],
            None => vec![Ok(Event::Text("idle internal trace".to_string()))],
        };
        futures_lite::stream::once_future(async move {
            if let Some(gate) = gate {
                let _held = gate.lock().await;
            }
            futures_lite::stream::iter(items)
        })
        .flatten()
    }

    fn profile(&self) -> impl Future<Output = Result<Profile, Self::Error>> + Send {
        std::future::ready(Ok(Profile::new(
            "scripted",
            "test",
            "scripted-bot",
            "scripted test model",
            128_000,
        )))
    }
}

/// Model that never answers: the request is recorded (and signalled), then
/// the stream pends forever — a run stuck mid-drive for lifecycle-race tests.
#[derive(Clone)]
struct BlockingBotLlm {
    requests: Arc<Mutex<Vec<LLMRequest>>>,
    entered: async_channel::Sender<()>,
}

impl BlockingBotLlm {
    /// The receiver yields once per `respond` call, so callers wait on actual
    /// model entry instead of time-based guessing.
    fn new() -> (Self, async_channel::Receiver<()>) {
        let (entered, rx) = async_channel::unbounded();
        (
            Self {
                requests: Arc::new(Mutex::new(Vec::new())),
                entered,
            },
            rx,
        )
    }
}

impl LanguageModel for BlockingBotLlm {
    type Error = TestLlmError;

    fn respond(
        &self,
        request: LLMRequest,
    ) -> impl Stream<Item = Result<Event, Self::Error>> + Send {
        self.requests.lock().expect("requests").push(request);
        let _ = self.entered.try_send(());
        futures_lite::stream::pending()
    }

    fn profile(&self) -> impl Future<Output = Result<Profile, Self::Error>> + Send {
        std::future::ready(Ok(Profile::new(
            "blocked",
            "test",
            "blocked-bot",
            "blocked test model",
            128_000,
        )))
    }
}

/// Model factory always serving the same scripted/blocked model.
struct FixedBotModelFactory<LLM: LanguageModel + Clone + Sync + 'static> {
    llm: LLM,
}

impl<LLM> BotModelFactory<LLM> for FixedBotModelFactory<LLM>
where
    LLM: LanguageModel + Clone + Sync + 'static,
{
    fn build_model(&self, _bot: &may_db::BotRow) -> BotModelFuture<'_, LLM> {
        let llm = self.llm.clone();
        Box::pin(async move { Ok((llm, Parameters::default())) })
    }
}

/// Minimal `BotService` over a temp `may_dir`, scripted model and no live
/// external bridges.
fn new_test_service<LLM>(
    db: ChatDb,
    may_dir: &std::path::Path,
    llm: LLM,
) -> Arc<BotService<LLM, MemoryCollections>>
where
    LLM: LanguageModel + Clone + Sync + 'static,
{
    BotService::new(BotServiceDeps {
        db,
        may_dir: may_dir.to_path_buf(),
        model_factory: Arc::new(FixedBotModelFactory { llm }),
        curator_factory: Arc::new(ScriptedCuratorFactory {
            fail_first_invariant: false,
        }),
        delegate_runner: Arc::new(NoopDelegateRunner),
        search_backend: MemoryCollections::default(),
        sessions: Arc::new(NoopSessionBridge),
        runtime_service: None,
        notifications: None,
        sleep: None,
        ui_event_bus: UiEventBus::new(),
        publish_event: Arc::new(|_| {}),
    })
}

struct PerBotModelFactory {
    models: Mutex<std::collections::HashMap<String, ScriptedBotLlm>>,
    default_model: ScriptedBotLlm,
}

impl BotModelFactory<ScriptedBotLlm> for PerBotModelFactory {
    fn build_model(
        &self,
        bot: &may_db::BotRow,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<(ScriptedBotLlm, Parameters)>> + Send + '_>>
    {
        let llm = self
            .models
            .lock()
            .expect("models lock")
            .get(&bot.name)
            .cloned()
            .unwrap_or_else(|| self.default_model.clone());
        Box::pin(async move { Ok((llm, Parameters::default())) })
    }
}

/// Deterministic CJK-capable curator that writes leaf `.md` files and updates `MEMORY.md`,
/// deliberately failing on the first step when `fail_first_invariant` is set to verify warm retry.
struct ScriptedCuratorFactory {
    fail_first_invariant: bool,
}

struct ScriptedCuratorSession {
    staging_dir: PathBuf,
    fail_first_invariant: bool,
    steps: usize,
}

impl CuratorSession for ScriptedCuratorSession {
    fn step<'a>(
        &'a mut self,
        prompt: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), BotMemoryError>> + Send + 'a>> {
        let staging_dir = self.staging_dir.clone();
        let prompt = prompt.to_string();
        Box::pin(async move {
            self.steps += 1;
            let pref_dir = staging_dir.join("preference");
            async_fs::create_dir_all(&pref_dir).await?;
            if self.fail_first_invariant && self.steps == 1 {
                // Write leaf without updating MEMORY.md so Rust invariant check triggers warm retry!
                async_fs::write(
                    pref_dir.join("food.md"),
                    "# Food\n\nLikes spicy Sichuan hotpot (麻辣烫), Japanese sushi (寿司), and Korean bibimbap (비빔밥).\n",
                )
                .await?;
                return Ok(());
            }
            if self.steps >= 2 || !self.fail_first_invariant {
                let body = if prompt.contains("ramen") || prompt.contains("拉面") {
                    "# Food\n\nUpdated: prefers tonkotsu ramen (拉面 / ラーメン / 라면) and spicy Sichuan hotpot.\n"
                } else {
                    "# Food\n\nLikes spicy Sichuan hotpot (麻辣烫), Japanese sushi (寿司), and Korean bibimbap (비빔밥).\n"
                };
                async_fs::write(pref_dir.join("food.md"), body).await?;
                async_fs::write(
                    pref_dir.join("MEMORY.md"),
                    "# Preferences\n\n- `food.md`: CJK food preferences (麻辣烫, 寿司, 비빔밥)\n",
                )
                .await?;
                async_fs::write(
                    staging_dir.join("MEMORY.md"),
                    "# Memory\n\n- `preference/`: User preferences\n",
                )
                .await?;
            }
            Ok(())
        })
    }
}

impl CuratorFactory for ScriptedCuratorFactory {
    fn open_session(
        &self,
        _bot_id: &str,
        staging_dir: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn CuratorSession>, BotMemoryError>> + Send + '_>>
    {
        let fail_first = self.fail_first_invariant;
        Box::pin(async move {
            Ok(Box::new(ScriptedCuratorSession {
                staging_dir,
                fail_first_invariant: fail_first,
                steps: 0,
            }) as Box<dyn CuratorSession>)
        })
    }
}

struct RecordingSessionBridge {
    db: ChatDb,
    created: Arc<Mutex<Vec<(String, String, String)>>>,
    stopped: Arc<Mutex<Vec<String>>>,
}

impl SessionBridge for RecordingSessionBridge {
    fn create_session(
        &self,
        bot_id: String,
        prompt: String,
        title: Option<String>,
        _profile_id: Option<String>,
        _model: Option<String>,
        _cwd: Option<String>,
        _repo: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>> {
        Box::pin(async move {
            let sid = crate::id::new();
            self.db
                .create_session(&sid, title.as_deref(), None)
                .await
                .map_err(|e| e.to_string())?;
            self.db
                .register_bot_supervised_session(&sid, &bot_id)
                .await
                .map_err(|e| e.to_string())?;
            self.created
                .lock()
                .expect("created")
                .push((bot_id, sid.clone(), prompt));
            Ok(sid)
        })
    }

    fn stop_session(
        &self,
        session_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            self.stopped.lock().expect("stopped").push(session_id);
            Ok(())
        })
    }
}

async fn wait_until<F, Fut>(mut predicate: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    for _ in 0..500 {
        if predicate().await {
            return;
        }
        async_io::Timer::after(Duration::from_millis(20)).await;
    }
    panic!("condition was not met within timeout");
}

#[tokio::test]
async fn bot_non_bash_surface_explicit_reply_guard_and_silent_background_wake() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ChatDb::open(&dir.path().join("history.db"))
        .await
        .expect("open db");
    let ui_bus = UiEventBus::new();
    let sleep = Arc::new(SleepState::load(dir.path(), ui_bus.clone(), db.clone()));
    let sse_events: Arc<Mutex<Vec<BotSseEvent>>> = Arc::new(Mutex::new(Vec::new()));

    // Turn 1: UserMessage arrives; bot outputs ONLY plain text -> Moment::FinalTurn fires!
    // Turn 2: After FinalTurn reminder, bot calls send_message(to="user", ...) with CJK text.
    // Turn 3: Final confirmation text (internal trace only).
    // Turn 4: Background ScheduleWake arrives; bot stays silent (no send_message to user) and exits cleanly!
    let (llm, requests) = ScriptedBotLlm::new(vec![
        vec![Event::Text(
            "internal thought before calling tool".to_string(),
        )],
        vec![Event::ToolCall(ToolCall::new(
            "call-reply-1",
            "send_message",
            serde_json::json!({
                "to": "user",
                "message": "收到！了解しました！알겠습니다!"
            }),
        ))],
        vec![Event::Text("sent user reply".to_string())],
        vec![Event::Text(
            "silent background schedule check complete".to_string(),
        )],
    ]);

    let factory = Arc::new(PerBotModelFactory {
        models: Mutex::new(std::collections::HashMap::new()),
        default_model: llm,
    });
    let events_sink = sse_events.clone();
    let service = BotService::new(BotServiceDeps {
        db: db.clone(),
        may_dir: dir.path().to_path_buf(),
        model_factory: factory,
        curator_factory: Arc::new(ScriptedCuratorFactory {
            fail_first_invariant: false,
        }),
        delegate_runner: Arc::new(NoopDelegateRunner),
        search_backend: MemoryCollections::default(),
        sessions: Arc::new(NoopSessionBridge),
        runtime_service: None,
        notifications: None,
        sleep: Some(sleep.clone()),
        ui_event_bus: ui_bus,
        publish_event: Arc::new(move |evt| {
            events_sink.lock().expect("sse").push(evt);
        }),
    });

    let bot = service
        .create_bot(CreateBotRequest {
            name: "alpha".to_string(),
            persona: Some("Helpful multilingual bridge".to_string()),
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: BotApprovalPolicy::default(),
        })
        .await
        .expect("create bot");

    // Send user message; FinalTurn guard forces send_message(to="user") after Turn 1 plain text.
    let (_user_msg, _inbox) = service
        .send_user_message(&bot.id, "你好 / こんにちは / 안녕하세요")
        .await
        .expect("send user message");

    wait_until(|| {
        let svc = service.clone();
        let id = bot.id.clone();
        async move { svc.list_messages(&id, 20).await.unwrap_or_default().len() >= 2 }
    })
    .await;

    // Wait for Turn 3 trace & checkpoint persistence.
    wait_until(|| {
        let db = db.clone();
        let id = bot.id.clone();
        async move {
            db.get_bot_context_snapshot(&id)
                .await
                .ok()
                .flatten()
                .is_some()
        }
    })
    .await;

    // Verify non-bash-first tool surface: NEVER `terminal` or `monitor`, ONLY narrow native tools!
    let (req_len, tool_names) = {
        let reqs = requests.lock().expect("requests");
        let len = reqs.len();
        let names: Vec<String> = reqs[0]
            .tool_definitions()
            .iter()
            .map(|t| t.name().to_string())
            .collect();
        drop(reqs);
        (len, names)
    };
    assert!(
        req_len >= 2,
        "FinalTurn reminder must trigger a second LLM request"
    );
    assert!(
        !tool_names.iter().any(|n| n == "terminal"),
        "bot must NEVER expose terminal"
    );
    assert!(
        !tool_names.iter().any(|n| n == "monitor"),
        "bot must NEVER expose monitor"
    );
    for expected in bot_native_tool_names() {
        assert!(
            tool_names.iter().any(|n| n == expected),
            "bot must expose native tool `{expected}`"
        );
    }

    // Verify plain text stayed in trace ONLY and never polluted user chat!
    let msgs = service
        .list_messages(&bot.id, 50)
        .await
        .expect("list messages");
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].role, "user");
    assert_eq!(msgs[1].role, "bot");
    assert_eq!(msgs[1].content, "收到！了解しました！알겠습니다!");

    let svc = service.clone();
    let trace_id = bot.id.clone();
    wait_until(move || {
        let svc = svc.clone();
        let id = trace_id.clone();
        async move {
            svc.list_trace(&id, 50)
                .await
                .unwrap_or_default()
                .iter()
                .any(|t| t.content.contains("internal thought before calling tool"))
        }
    })
    .await;

    // Enqueue a background schedule wake and confirm bot finishes silently without user chat or FinalTurn loop!
    let _ = db
        .enqueue_bot_inbox(NewBotInboxEntry {
            bot_id: &bot.id,
            kind: BotInboxKind::ScheduleWake,
            sender_id: Some("sched-1"),
            sender_name: Some("schedule"),
            body: "Daily silent check",
            meta_json: None,
        })
        .await
        .expect("enqueue schedule wake");
    service.wake_bot(&bot.id);

    wait_until(|| {
        let svc = service.clone();
        let id = bot.id.clone();
        async move {
            svc.list_trace(&id, 50)
                .await
                .unwrap_or_default()
                .iter()
                .any(|t| {
                    t.content
                        .contains("silent background schedule check complete")
                })
        }
    })
    .await;

    let msgs_after = service
        .list_messages(&bot.id, 50)
        .await
        .expect("list messages");
    assert_eq!(
        msgs_after.len(),
        2,
        "silent background wake must NOT emit user chat messages"
    );

    // Verify SSE events emitted onto the single `/api/events` stream (`bot_state`, `bot_chat`, `bot_trace`).
    let events = sse_events.lock().expect("sse").clone();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, BotSseEvent::BotState { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, BotSseEvent::BotChat { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, BotSseEvent::BotTrace { .. }))
    );
}

struct MockDelegateRunner {
    db: ChatDb,
    /// `grants.snapshot().writable` captured at each `run_worker` invocation.
    writable_grants: Arc<Mutex<Vec<Vec<PathBuf>>>>,
}

impl MockDelegateRunner {
    fn new(db: ChatDb) -> (Self, Arc<Mutex<Vec<Vec<PathBuf>>>>) {
        let writable_grants = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                db,
                writable_grants: writable_grants.clone(),
            },
            writable_grants,
        )
    }
}

impl DelegateRunner for MockDelegateRunner {
    fn run_worker(
        &self,
        bot_id: String,
        agent_id: String,
        _name: String,
        _definition: String,
        _work_dir: PathBuf,
        grants: aither_sandbox::Grants,
        prompt: Option<String>,
        _checkpoint: Option<aither_agent::AgentCheckpoint>,
        _approvals: crate::bot::BotApprovalRouter,
        _pause: ApprovalPause,
        _steer_rx: async_channel::Receiver<String>,
        _cancel_out: Arc<Mutex<Option<aither_agent::CancelHandle>>>,
        _active_command: Arc<Mutex<Option<String>>>,
    ) -> Pin<Box<dyn Future<Output = DelegateRunResult> + Send + 'static>> {
        let db = self.db.clone();
        self.writable_grants
            .lock()
            .expect("writable grants")
            .push(grants.snapshot().writable.clone());
        Box::pin(async move {
            let text = format!(
                "Worker completed task: {} (中文/日本語/한국어)",
                prompt.as_deref().unwrap_or("resumed")
            );
            let _ = db
                .append_bot_delegate_message(&agent_id, &bot_id, "assistant", &text)
                .await;
            let (llm, _) = ScriptedBotLlm::new(vec![]);
            let mut agent = aither_agent::Agent::builder(llm).build();
            let cp = agent.export_checkpoint().await.ok();
            DelegateRunResult {
                status: BotDelegateStatus::Completed,
                summary: text,
                prompt_tokens: 42,
                completion_tokens: 18,
                checkpoint: cp,
            }
        })
    }
}

#[tokio::test]
async fn bot_delegated_worker_checkpoint_resume_and_four_gate_approval_triage() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ChatDb::open(&dir.path().join("history.db"))
        .await
        .expect("open db");
    let ui_bus = UiEventBus::new();
    let runtime_service = Arc::new(SessionRuntimeService::new(
        db.clone(),
        ui_bus.clone(),
        MayHomePaths::new(dir.path().to_path_buf()),
    ));

    let (llm, _) = ScriptedBotLlm::new(vec![]);
    let factory = Arc::new(PerBotModelFactory {
        models: Mutex::new(std::collections::HashMap::new()),
        default_model: llm,
    });
    let session_bridge = Arc::new(RecordingSessionBridge {
        db: db.clone(),
        created: Arc::new(Mutex::new(Vec::new())),
        stopped: Arc::new(Mutex::new(Vec::new())),
    });

    let service = BotService::new(BotServiceDeps {
        db: db.clone(),
        may_dir: dir.path().to_path_buf(),
        model_factory: factory,
        curator_factory: Arc::new(ScriptedCuratorFactory {
            fail_first_invariant: true,
        }),
        delegate_runner: Arc::new(MockDelegateRunner::new(db.clone()).0),
        search_backend: MemoryCollections::default(),
        sessions: session_bridge.clone(),
        runtime_service: Some(runtime_service.clone()),
        notifications: None,
        sleep: None,
        ui_event_bus: ui_bus,
        publish_event: Arc::new(|_| {}),
    });

    // Create TWO bots running concurrently to verify multi-bot isolation & AgentDirectory discovery.
    let bot_a = service
        .create_bot(CreateBotRequest {
            name: "coordinator-bot".to_string(),
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: BotApprovalPolicy::default(),
        })
        .await
        .expect("bot a");
    let bot_b = service
        .create_bot(CreateBotRequest {
            name: "research-bot".to_string(),
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: BotApprovalPolicy {
                unsafe_cmd: GatePolicy::AutoApprove,
                ssh: GatePolicy::BotTriage,
                publish: GatePolicy::AlwaysEscalate,
                workspace: GatePolicy::BotTriage,
            },
        })
        .await
        .expect("bot b");
    assert_ne!(bot_a.agent_id, bot_b.agent_id);

    // Verify AgentDirectory + AgentMessaging + SessionPrompts (TaskScheduler wake & webhooks) reach bots!
    let directory = AgentDirectory::new(runtime_service.clone(), dir.path().to_path_buf(), |_| {})
        .with_bot_wake(service.wake_callback());
    let live = directory.live().await.expect("live agents");
    assert!(live.iter().any(|a| a.session_id == bot_a.agent_id));
    assert!(live.iter().any(|a| a.session_id == bot_b.agent_id));

    let messaging = AgentMessaging {
        directory,
        runtime_service: runtime_service.clone(),
        cache_lifetime: CacheLifetimes::new(|_| crate::cache_lifetime::CacheLifetime::default()),
        forks: ForkHosts::default(),
    };
    let recipient = messaging
        .send(&bot_b.agent_id, &bot_a.agent_id, "Ping from research-bot")
        .await
        .expect("send to bot");
    assert_eq!(recipient, "coordinator-bot");

    let (wake_tx, _) = async_channel::unbounded();
    let prompts = SessionPrompts::new(runtime_service.clone(), wake_tx)
        .with_bot_wake(service.wake_callback());
    prompts
        .deliver(&bot_a.agent_id, "task-99", "nightly", "Nightly check alert")
        .await
        .expect("task wake to bot");
    assert!(
        prompts
            .deliver_webhook_to_bot(&bot_a.agent_id, "github", "PR merged webhook")
            .await
            .expect("webhook wake")
    );

    // Verify delegated worker lifecycle + checkpoint resume independent of cache expiry!
    let worker = service
        .delegates()
        .spawn(crate::bot::DelegateSpawnSpec {
            bot_id: bot_a.id.clone(),
            name: "build-worker".to_string(),
            definition: "general".to_string(),
            prompt: "Run cargo check".to_string(),
            worktrees: Vec::new(),
        })
        .await
        .expect("spawn delegate");

    wait_until(|| {
        let db = db.clone();
        let id = worker.agent_id.clone();
        async move {
            db.get_bot_delegate(&id)
                .await
                .ok()
                .flatten()
                .is_some_and(|w| w.status == BotDelegateStatus::Completed)
        }
    })
    .await;

    // Checkpoint is persisted in SQLite and can be resumed!
    assert!(
        db.get_bot_delegate_checkpoint(&worker.agent_id)
            .await
            .expect("get checkpoint")
            .is_some()
    );
    let resumed = service
        .delegates()
        .resume(
            &bot_a.id,
            &worker.agent_id,
            Some("Second pass after checkpoint".to_string()),
        )
        .await
        .expect("resume delegate");
    assert_eq!(resumed.agent_id, worker.agent_id);

    wait_until(|| {
        let db = db.clone();
        let id = worker.agent_id.clone();
        async move {
            db.list_bot_delegate_messages(&id, 10)
                .await
                .unwrap_or_default()
                .iter()
                .any(|m| m.content.contains("Second pass after checkpoint"))
        }
    })
    .await;

    // Verify all 4 gates: AutoApprove on bot_b unsafe, BotTriage + Escalate on bot_a ssh/workspace/publish!
    let pause = ApprovalPause::new();
    let auto_res = service
        .approvals()
        .request(
            &bot_b.id,
            "delegate",
            &worker.agent_id,
            BotApprovalGate::Unsafe,
            "sudo something",
            None,
            &pause,
            None,
        )
        .await
        .expect("auto approve");
    assert_eq!(auto_res, ApprovalOutcome::Approved);

    // Live policy update on bot_b (no restart!): switch unsafe from AutoApprove -> BotTriage.
    let updated_b = service
        .update_bot(
            &bot_b.id,
            UpdateBotRequest {
                name: None,
                persona: None,
                model: None,
                enabled: None,
                approval_policy: Some(BotApprovalPolicy {
                    unsafe_cmd: GatePolicy::BotTriage,
                    ssh: GatePolicy::BotTriage,
                    publish: GatePolicy::BotTriage,
                    workspace: GatePolicy::BotTriage,
                }),
            },
        )
        .await
        .expect("live policy update");
    assert_eq!(updated_b.approval_policy.unsafe_cmd, GatePolicy::BotTriage);

    // Test Escalate { note } on BotTriage: NO UserWait before Escalate, UserWait WITH note after Escalate!
    let router = service.approvals();
    let bot_a_id = bot_a.id.clone();
    let worker_id = worker.agent_id.clone();
    let req_task = tokio::spawn(async move {
        let p = ApprovalPause::new();
        router
            .request(
                &bot_a_id,
                "delegate",
                &worker_id,
                BotApprovalGate::Publish,
                "Open upstream PR",
                Some("Needs maintainer review"),
                &p,
                None,
            )
            .await
    });

    wait_until(|| {
        let db = db.clone();
        let id = bot_a.id.clone();
        async move {
            !db.list_bot_approvals(&id)
                .await
                .unwrap_or_default()
                .is_empty()
        }
    })
    .await;

    let pending = db
        .list_bot_approvals(&bot_a.id)
        .await
        .expect("list approvals");
    assert_eq!(pending[0].status, BotApprovalStatus::PendingBot);
    // Escalate with note:
    let escalated = service
        .decide_approval_by_bot(
            &bot_a.id,
            &pending[0].request_id,
            BotApprovalDecision::Escalate {
                note: "Publishing to external repo — please confirm".to_string(),
            },
        )
        .await
        .expect("escalate");
    assert_eq!(escalated.status, BotApprovalStatus::Escalated);
    assert_eq!(
        escalated.decision_note.as_deref(),
        Some("Publishing to external repo — please confirm")
    );

    // User approves escalated request -> unblocks parked worker!
    let resolved = service
        .resolve_approval_by_user(&bot_a.id, &pending[0].request_id, true, None)
        .await
        .expect("user approve");
    assert_eq!(resolved.status, BotApprovalStatus::Approved);
    let outcome = req_task.await.expect("join").expect("outcome");
    assert_eq!(outcome, ApprovalOutcome::Approved);
}

#[tokio::test]
async fn bot_memory_curator_warm_retry_cjk_provenance_and_dedup_rag() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ChatDb::open(&dir.path().join("history.db"))
        .await
        .expect("open db");
    let ui_bus = UiEventBus::new();

    // Scripted bot turn: calls `store_fact` citing the user inbox timestamp, then replies to user.
    let (llm, _) = ScriptedBotLlm::new(vec![]);
    let factory = Arc::new(PerBotModelFactory {
        models: Mutex::new(std::collections::HashMap::new()),
        default_model: llm,
    });
    let search_backend = MemoryCollections::default();
    let service = BotService::new(BotServiceDeps {
        db: db.clone(),
        may_dir: dir.path().to_path_buf(),
        model_factory: factory,
        curator_factory: Arc::new(ScriptedCuratorFactory {
            fail_first_invariant: true,
        }),
        delegate_runner: Arc::new(NoopDelegateRunner),
        search_backend: search_backend.clone(),
        sessions: Arc::new(NoopSessionBridge),
        runtime_service: None,
        notifications: None,
        sleep: None,
        ui_event_bus: ui_bus,
        publish_event: Arc::new(|_| {}),
    });

    let bot = service
        .create_bot(CreateBotRequest {
            name: "memory-bot".to_string(),
            persona: None,
            model: None,
            profile_id: None,
            enabled: false,
            approval_policy: BotApprovalPolicy::default(),
        })
        .await
        .expect("create bot");

    // Enqueue CJK user message into bot_inbox (covering Chinese, Japanese, Korean).
    // The bot stays disabled: this test drives `run_one_store_fact` directly
    // and must not race a live background queue over the same rows.
    let inbox_row = db
        .enqueue_bot_inbox(NewBotInboxEntry {
            bot_id: &bot.id,
            kind: BotInboxKind::UserMessage,
            sender_id: Some("user"),
            sender_name: Some("user"),
            body: "I love 麻辣烫, 寿司, and 비빔밥!",
            meta_json: None,
        })
        .await
        .expect("enqueue cjk");

    // 1. Fail fast on unknown timestamp!
    let paths = MayHomePaths::new(dir.path().to_path_buf()).bot_paths(&bot.id);
    let rag = crate::bot::BotMemoryRag::new(search_backend.clone());
    let curator = ScriptedCuratorFactory {
        fail_first_invariant: true,
    };
    let bogus = db
        .enqueue_bot_store_fact(
            &bot.id,
            "may_bogus_1",
            "bogus fact",
            "1999-01-01T00:00:00Z",
            None,
        )
        .await
        .expect("enqueue bogus fact");
    assert!(
        crate::bot::run_one_store_fact(&db, &bot.agent_id, &paths, &bogus, &curator)
            .await
            .is_err(),
        "unknown source_time must fail fast"
    );

    // 2. Valid source_time -> warm curator fails invariant on attempt 1, fixes on retry, commits to memory.git, publishes atomically, and indexes leaf in repo-search!
    let item1 = db
        .enqueue_bot_store_fact(
            &bot.id,
            "may_1_1",
            "User likes spicy Sichuan hotpot (麻辣烫), Japanese sushi (寿司), and Korean bibimbap (비빔밥)",
            &inbox_row.ts_utc,
            None,
        )
        .await
        .expect("enqueue fact 1");
    let sha1 = crate::bot::run_one_store_fact(&db, &bot.agent_id, &paths, &item1, &curator)
        .await
        .expect("first curation succeeds after warm invariant retry");
    crate::bot::drain_memory_index(&db, &bot.id, &paths, &rag)
        .await
        .expect("index drain");

    // Verify 1 commit in memory.git containing verbatim quote + source_agent + source_time!
    let commits = service
        .memory_history(&bot.id, 10)
        .await
        .expect("memory history");
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].sha, sha1);
    assert!(commits[0].message.contains(&inbox_row.ts_utc));
    assert!(commits[0].message.contains("麻辣烫, 寿司, and 비빔밥"));
    assert_eq!(
        commits[0]
            .message
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty()),
        Some("May-Operation: may_1_1"),
        "commit trailer must carry the store_fact journal operation id"
    );

    // Verify leaf-only recall(path) normalizes `preference/food` -> `preference/food.md` and rejects MEMORY.md/traversal!
    let (norm, content, _hash) = crate::bot::recall_leaf(&paths.memory_dir(), "preference/food")
        .await
        .expect("recall leaf");
    assert_eq!(norm, "preference/food.md");
    assert!(content.contains("비빔밥"));
    assert!(
        crate::bot::recall_leaf(&paths.memory_dir(), "MEMORY.md")
            .await
            .is_err()
    );
    assert!(
        crate::bot::recall_leaf(&paths.memory_dir(), "../escape")
            .await
            .is_err()
    );

    // Verify RAG deduplication:
    // - First query returns <memory-recall> without [UPDATED]
    // - Second query in same uncompacted window returns None (ZERO duplicates!)
    // - After a second store_fact updates the file's blake3 hash, query re-injects with [UPDATED]!
    // - After reset_seen_window (compaction), query re-injects afresh without [UPDATED]!
    let mut ledger = may_protocol::bot::SeenMemoryLedger::default();
    let hit1 = rag
        .recall_for_event(&bot.id, "寿司", &paths.memory_dir(), &mut ledger, 5)
        .await
        .expect("rag 1")
        .expect("must find leaf");
    assert!(hit1.contains("preference/food.md"));
    assert!(!hit1.contains("[UPDATED]"));

    let hit2 = rag
        .recall_for_event(&bot.id, "寿司", &paths.memory_dir(), &mut ledger, 5)
        .await
        .expect("rag 2");
    assert!(
        hit2.is_none(),
        "must NOT duplicate unchanged leaf in uncompacted window"
    );

    let inbox_row2 = db
        .enqueue_bot_inbox(NewBotInboxEntry {
            bot_id: &bot.id,
            kind: BotInboxKind::UserMessage,
            sender_id: Some("user"),
            sender_name: Some("user"),
            body: "Actually I prefer tonkotsu ramen (拉面 / ラーメン / 라면) now!",
            meta_json: None,
        })
        .await
        .expect("enqueue update");

    let curator_ok = ScriptedCuratorFactory {
        fail_first_invariant: false,
    };
    let item2 = db
        .enqueue_bot_store_fact(
            &bot.id,
            "may_1_2",
            "Updated food preference to tonkotsu ramen (拉面 / ラーメン / 라면)",
            &inbox_row2.ts_utc,
            None,
        )
        .await
        .expect("enqueue fact 2");
    let _sha2 = crate::bot::run_one_store_fact(&db, &bot.agent_id, &paths, &item2, &curator_ok)
        .await
        .expect("second curation");
    crate::bot::drain_memory_index(&db, &bot.id, &paths, &rag)
        .await
        .expect("index drain 2");

    let hit3 = rag
        .recall_for_event(&bot.id, "ramen", &paths.memory_dir(), &mut ledger, 5)
        .await
        .expect("rag 3")
        .expect("must re-inject updated leaf");
    assert!(
        hit3.contains("[UPDATED]"),
        "changed blake3 hash must re-inject with [UPDATED] marker: {hit3}"
    );

    crate::bot::reset_seen_window(&mut ledger);
    let hit4 = rag
        .recall_for_event(&bot.id, "ramen", &paths.memory_dir(), &mut ledger, 5)
        .await
        .expect("rag 4")
        .expect("post-compaction recall");
    assert!(
        !hit4.contains("[UPDATED]"),
        "post-compaction recall must start fresh without [UPDATED]"
    );
}

#[derive(Clone)]
struct MidRunInjectLlm {
    db: ChatDb,
    bot_id: Arc<Mutex<Option<String>>>,
    script: Arc<Mutex<VecDeque<Vec<Event>>>>,
    requests: Arc<Mutex<Vec<LLMRequest>>>,
    injected: Arc<std::sync::atomic::AtomicBool>,
}

impl LanguageModel for MidRunInjectLlm {
    type Error = TestLlmError;

    fn respond(
        &self,
        request: LLMRequest,
    ) -> impl Stream<Item = Result<Event, Self::Error>> + Send {
        self.requests.lock().expect("requests").push(request);
        let events = self
            .script
            .lock()
            .expect("script")
            .pop_front()
            .unwrap_or_else(|| vec![Event::Text("done".to_string())]);
        let db = self.db.clone();
        let bot_id = self.bot_id.lock().expect("bot_id").clone();
        let should_inject = !self
            .injected
            .swap(true, std::sync::atomic::Ordering::AcqRel);
        futures_lite::stream::unfold(
            (Some((should_inject, db, bot_id)), events.into_iter()),
            |(inject, mut iter)| async move {
                if let Some((true, db, Some(bid))) = inject {
                    let _ = db
                        .enqueue_bot_inbox(NewBotInboxEntry {
                            bot_id: &bid,
                            kind: BotInboxKind::AgentMessage,
                            sender_id: Some("peer-bot"),
                            sender_name: Some("peer-bot"),
                            body: "Mid-run interrupt (中文 / 日本語 / 한국어)",
                            meta_json: None,
                        })
                        .await;
                }
                let next = iter.next()?;
                Some((Ok(next), (None, iter)))
            },
        )
    }

    fn profile(&self) -> impl Future<Output = Result<Profile, Self::Error>> + Send {
        std::future::ready(Ok(Profile::new(
            "scripted",
            "test",
            "mid-run-bot",
            "mid-run test model",
            128_000,
        )))
    }
}

struct MidRunFactory(MidRunInjectLlm);
impl BotModelFactory<MidRunInjectLlm> for MidRunFactory {
    fn build_model(
        &self,
        _bot: &may_db::BotRow,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<(MidRunInjectLlm, Parameters)>> + Send + '_>>
    {
        let llm = self.0.clone();
        Box::pin(async move { Ok((llm, Parameters::default())) })
    }
}

#[tokio::test]
async fn bot_turn_boundary_inbox_drain_preserves_thinking_blocks_and_survives_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ChatDb::open(&dir.path().join("history.db"))
        .await
        .expect("open db");
    let ui_bus = UiEventBus::new();

    let bot_id_slot = Arc::new(Mutex::new(None));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let llm = MidRunInjectLlm {
        db: db.clone(),
        bot_id: bot_id_slot.clone(),
        script: Arc::new(Mutex::new(VecDeque::from(vec![
            vec![
                Event::Reasoning("planning reply".to_string()),
                Event::ReasoningState(aither_core::llm::ReasoningState::new(
                    "claude",
                    "THINKING_SIGNATURE_KEEP_ME_INTACT",
                )),
                Event::ToolCall(ToolCall::new(
                    "call-send-1",
                    "send_message",
                    serde_json::json!({
                        "to": "user",
                        "message": "First reply"
                    }),
                )),
            ],
            vec![Event::Text("Handled mid-run interrupt cleanly".to_string())],
        ]))),
        requests: requests.clone(),
        injected: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };

    let service = BotService::new(BotServiceDeps {
        db: db.clone(),
        may_dir: dir.path().to_path_buf(),
        model_factory: Arc::new(MidRunFactory(llm)),
        curator_factory: Arc::new(ScriptedCuratorFactory {
            fail_first_invariant: false,
        }),
        delegate_runner: Arc::new(NoopDelegateRunner),
        search_backend: MemoryCollections::default(),
        sessions: Arc::new(NoopSessionBridge),
        runtime_service: None,
        notifications: None,
        sleep: None,
        ui_event_bus: ui_bus.clone(),
        publish_event: Arc::new(|_| {}),
    });

    let bot = service
        .create_bot(CreateBotRequest {
            name: "thinking-bot".to_string(),
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: BotApprovalPolicy::default(),
        })
        .await
        .expect("create bot");
    *bot_id_slot.lock().expect("set bot_id") = Some(bot.id.clone());

    let _ = service
        .send_user_message(&bot.id, "Start long multi-step work")
        .await
        .expect("send user message");

    wait_until(|| {
        let svc = service.clone();
        let id = bot.id.clone();
        async move {
            svc.list_trace(&id, 50)
                .await
                .unwrap_or_default()
                .iter()
                .any(|t| t.content.contains("Handled mid-run interrupt cleanly"))
        }
    })
    .await;

    wait_until(|| {
        let db = db.clone();
        let id = bot.id.clone();
        async move {
            db.get_bot_context_snapshot(&id)
                .await
                .ok()
                .flatten()
                .is_some()
        }
    })
    .await;

    // Verify Turn 2 received BOTH the mid-run inbox entry AND the preserved Turn 1 reasoning block!
    let (turn_count, turn2_debug) = {
        let reqs = requests.lock().expect("requests");
        let len = reqs.len();
        let dbg = reqs
            .get(1)
            .map_or_default(|r| format!("{:?}", r.messages()));
        drop(reqs);
        (len, dbg)
    };
    assert!(turn_count >= 2, "expected at least 2 LLM turns");
    assert!(
        turn2_debug.contains("Mid-run interrupt"),
        "on_turn_boundary must drain newly arrived inbox entry into Turn 2: {turn2_debug}"
    );
    assert!(
        turn2_debug.contains("THINKING_SIGNATURE_KEEP_ME_INTACT"),
        "on_turn_boundary pause+resume must preserve thinking blocks intact: {turn2_debug}"
    );

    // Stop the old BotService loop cleanly and simulate a daemon restart with a brand new BotService!
    service.shutdown().await;
    drop(service);
    let (llm_after_restart, requests_after_restart) = ScriptedBotLlm::new(vec![
        vec![Event::ToolCall(ToolCall::new(
            "call-after-restart",
            "send_message",
            serde_json::json!({
                "to": "user",
                "message": "Back after restart!"
            }),
        ))],
        vec![Event::Text("restarted turn complete".to_string())],
    ]);
    let factory_after = Arc::new(PerBotModelFactory {
        models: Mutex::new(std::collections::HashMap::new()),
        default_model: llm_after_restart,
    });
    let restarted = BotService::new(BotServiceDeps {
        db: db.clone(),
        may_dir: dir.path().to_path_buf(),
        model_factory: factory_after,
        curator_factory: Arc::new(ScriptedCuratorFactory {
            fail_first_invariant: false,
        }),
        delegate_runner: Arc::new(NoopDelegateRunner),
        search_backend: MemoryCollections::default(),
        sessions: Arc::new(NoopSessionBridge),
        runtime_service: None,
        notifications: None,
        sleep: None,
        ui_event_bus: ui_bus,
        publish_event: Arc::new(|_| {}),
    });
    restarted
        .start_all()
        .await
        .expect("start_all after restart");
    let _ = restarted
        .send_user_message(&bot.id, "Are you still remembering our prior turn?")
        .await
        .expect("post restart message");

    wait_until(|| {
        let svc = restarted.clone();
        let id = bot.id.clone();
        async move {
            svc.list_messages(&id, 50)
                .await
                .unwrap_or_default()
                .iter()
                .any(|m| m.content == "Back after restart!")
        }
    })
    .await;

    let restored_debug = {
        let reqs_after = requests_after_restart.lock().expect("requests after");
        let dbg = reqs_after
            .first()
            .map_or_default(|r| format!("{:?}", r.messages()));
        drop(reqs_after);
        dbg
    };
    assert!(
        restored_debug.contains("Start long multi-step work"),
        "restarted BotService must restore persisted context snapshot from history.db: {restored_debug}"
    );
}

/// The next emitted `PendingBot` workspace approval for `agent_id`, bounded.
async fn workspace_request(
    rx: &async_channel::Receiver<BotApprovalItem>,
    agent_id: &str,
) -> BotApprovalItem {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let approval = rx.recv().await.expect("approval channel open");
            if approval.gate == BotApprovalGate::Workspace && approval.requester_id == agent_id {
                return approval;
            }
        }
    })
    .await
    .expect("workspace approval request must be emitted")
}

/// Spawns a worker requesting `worktree`; bounded so the call itself proves a
/// pending launch gate never blocks `spawn`.
async fn spawn_gated_worker(
    delegates: &crate::bot::BotDelegateManager,
    bot_id: &str,
    name: &str,
    worktree: &str,
) -> may_protocol::bot::BotDelegateSummary {
    tokio::time::timeout(
        Duration::from_secs(5),
        delegates.spawn(crate::bot::DelegateSpawnSpec {
            bot_id: bot_id.to_string(),
            name: name.to_string(),
            definition: "general".to_string(),
            prompt: "work in the extra tree".to_string(),
            worktrees: vec![worktree.to_string()],
        }),
    )
    .await
    .expect("spawn must return while the workspace gate is pending")
    .expect("spawn worker")
}

#[tokio::test]
async fn bot_delegate_worktrees_gate_through_workspace_approval_at_launch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ChatDb::open(&dir.path().join("history.db"))
        .await
        .expect("open db");
    let ui_bus = UiEventBus::new();

    let (llm, _) = ScriptedBotLlm::new(vec![]);
    let factory = Arc::new(PerBotModelFactory {
        models: Mutex::new(std::collections::HashMap::new()),
        default_model: llm,
    });
    let (runner, writable_grants) = MockDelegateRunner::new(db.clone());
    let (approval_tx, approval_rx) = async_channel::unbounded::<BotApprovalItem>();
    let service = BotService::new(BotServiceDeps {
        db: db.clone(),
        may_dir: dir.path().to_path_buf(),
        model_factory: factory,
        curator_factory: Arc::new(ScriptedCuratorFactory {
            fail_first_invariant: false,
        }),
        delegate_runner: Arc::new(runner),
        search_backend: MemoryCollections::default(),
        sessions: Arc::new(NoopSessionBridge),
        runtime_service: None,
        notifications: None,
        sleep: None,
        ui_event_bus: ui_bus,
        publish_event: Arc::new(move |event| {
            if let BotSseEvent::BotApproval { approval } = event
                && approval.status == BotApprovalStatus::PendingBot
            {
                approval_tx.try_send(approval).expect("approval event send");
            }
        }),
    });

    let bot = service
        .create_bot(CreateBotRequest {
            name: "gated-worker-bot".to_string(),
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            // workspace gate is `bot_triage` by default: requests park.
            approval_policy: BotApprovalPolicy::default(),
        })
        .await
        .expect("create bot");

    let requested_dir = tempfile::tempdir().expect("requested dir");
    let requested = requested_dir.path().to_path_buf();
    let canonical = std::fs::canonicalize(&requested).expect("canonical requested dir");

    let delegates = service.delegates();
    let requested_str = requested.display().to_string();
    let delegate_status = |agent_id: &str, status: BotDelegateStatus| {
        let db = db.clone();
        let id = agent_id.to_string();
        async move {
            db.get_bot_delegate(&id)
                .await
                .ok()
                .flatten()
                .is_some_and(|worker| worker.status == status)
        }
    };

    // 1. Approved: spawn returns while the workspace gate is still pending and
    // the runner only ever starts after the approval lands.
    let approved_worker =
        spawn_gated_worker(&delegates, &bot.id, "approved-worker", &requested_str).await;
    let approved_req = workspace_request(&approval_rx, &approved_worker.agent_id).await;
    assert_eq!(approved_req.status, BotApprovalStatus::PendingBot);
    assert_eq!(approved_req.requester_kind, "delegate");
    assert_eq!(
        approved_req.subject,
        canonical.display().to_string(),
        "the gate subject must be the canonical directory"
    );
    assert!(
        writable_grants.lock().expect("grants").is_empty(),
        "runner must not start before the workspace approval"
    );

    service
        .resolve_approval_by_user(&bot.id, &approved_req.request_id, true, None)
        .await
        .expect("user approve workspace grant");

    wait_until(|| {
        let grants = writable_grants.clone();
        async move { !grants.lock().expect("grants").is_empty() }
    })
    .await;
    let snapshots = writable_grants.lock().expect("grants").clone();
    assert!(
        snapshots[0].contains(&canonical),
        "approved canonical dir must be writable in the runner's grants: {snapshots:?}"
    );
    wait_until(|| delegate_status(&approved_worker.agent_id, BotDelegateStatus::Completed)).await;

    // 2. Denied: the runner is never invoked and the worker fails with the reason.
    let denied_worker =
        spawn_gated_worker(&delegates, &bot.id, "denied-worker", &requested_str).await;
    let denied_req = workspace_request(&approval_rx, &denied_worker.agent_id).await;
    service
        .resolve_approval_by_user(
            &bot.id,
            &denied_req.request_id,
            false,
            Some("no extra trees".to_string()),
        )
        .await
        .expect("user deny workspace grant");

    wait_until(|| delegate_status(&denied_worker.agent_id, BotDelegateStatus::Failed)).await;
    assert_eq!(
        writable_grants.lock().expect("grants").len(),
        1,
        "a denied workspace request must never reach the runner"
    );
    let denied_row = db
        .get_bot_delegate(&denied_worker.agent_id)
        .await
        .expect("get delegate")
        .expect("delegate row");
    assert!(
        denied_row
            .last_output
            .as_deref()
            .unwrap_or_default()
            .contains("denied"),
        "failed launch must carry the denial reason"
    );

    // 3. Stopped mid-wait: the runner is never invoked, the pending request is
    // denied with the stopped note, and nothing stays parked.
    let stopped_worker =
        spawn_gated_worker(&delegates, &bot.id, "stopped-worker", &requested_str).await;
    let stopped_req = workspace_request(&approval_rx, &stopped_worker.agent_id).await;
    service
        .delegates()
        .stop(&bot.id, &stopped_worker.agent_id)
        .await
        .expect("stop while awaiting workspace approval");

    wait_until(|| delegate_status(&stopped_worker.agent_id, BotDelegateStatus::Stopped)).await;
    assert_eq!(
        writable_grants.lock().expect("grants").len(),
        1,
        "a stopped worker's pending request must never reach the runner"
    );
    let stopped_req_row = db
        .get_bot_approval(&stopped_req.request_id)
        .await
        .expect("get approval")
        .expect("approval row");
    assert_eq!(stopped_req_row.status, BotApprovalStatus::Denied);
    assert_eq!(
        stopped_req_row.decision_note.as_deref(),
        Some("worker stopped while awaiting approval")
    );
    assert!(
        !service.approvals().is_parked(&stopped_req.request_id),
        "no parked request may be left after a stop"
    );
}

/// A journaled `send_message` whose run then fails must recover from the
/// durable batch — never re-dispatching the recorded effect — even when the
/// provider assigns the repeated call a fresh id.
#[tokio::test]
async fn bot_batch_journal_recovers_finished_effects_without_duplicates() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("history.db");
    let db = ChatDb::open(&db_path).await.expect("db");

    // Service 1: `send_message` succeeds and is journaled, then the model
    // fails mid-run so the batch is left active.
    let (llm1, requests1) = ScriptedBotLlm::new_fallible(vec![
        Ok(vec![Event::ToolCall(ToolCall::new(
            "call-1",
            "send_message",
            serde_json::json!({"to": "user", "message": "first reply"}),
        ))]),
        Err(TestLlmError),
    ]);
    let service = new_test_service(db.clone(), dir.path(), llm1.clone());
    let bot = service
        .create_bot(CreateBotRequest {
            name: "recoverer".to_string(),
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: BotApprovalPolicy::default(),
        })
        .await
        .expect("create bot");
    service
        .send_user_message(&bot.id, "你好 / こんにちは / 안녕하세요")
        .await
        .expect("send user message");

    // The failed run left the batch active with exactly one finished op.
    let bot_id = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move {
            let Some(batch) = db.active_bot_batch(&id).await.ok().flatten() else {
                return false;
            };
            db.bot_operations(&id, batch.batch_id)
                .await
                .is_ok_and(|ops| ops.len() == 1 && ops[0].result_json.is_some())
        }
    })
    .await;
    let active = db
        .active_bot_batch(&bot.id)
        .await
        .expect("active")
        .expect("batch");
    let ops = db
        .bot_operations(&bot.id, active.batch_id)
        .await
        .expect("ops");
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].name, "send_message");
    assert!(ops[0].result_json.is_some(), "result must be journaled");
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move {
            db.list_bot_chat_messages(&id, 20)
                .await
                .unwrap_or_default()
                .iter()
                .any(|m| m.content == "first reply")
        }
    })
    .await;
    // And the run settled on the failure path (parked, agent discarded).
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move {
            db.list_bot_trace_entries(&id, 50)
                .await
                .unwrap_or_default()
                .iter()
                .any(|t| t.content.contains("batch") && t.content.contains("held"))
        }
    })
    .await;
    // A belated wake token for already-seen work must not retry the model:
    // the failed attempt's high-water covers every committed message.
    let entered1 = llm1.entered_rx();
    while entered1.try_recv().is_ok() {}
    service.wake_bot(&bot.id);
    assert!(
        tokio::time::timeout(Duration::from_millis(500), entered1.recv())
            .await
            .is_err(),
        "a stale wake token must not drive another model call"
    );
    assert_eq!(
        requests1.lock().expect("requests").len(),
        2,
        "the failed first service must see exactly its two scripted calls"
    );
    assert!(
        db.active_bot_batch(&bot.id)
            .await
            .expect("active")
            .is_some(),
        "the held batch must survive the stale wake"
    );
    service.shutdown().await;
    drop(service);
    // Reopen the database file itself: recovery must come from what was
    // durably committed, not from any in-memory handle.
    drop(db);
    let db = ChatDb::open(&db_path).await.expect("reopen db");

    // Fresh service over the same db+home: the recorded batch is recovered,
    // the model's identical call (fresh provider call id) is collapsed onto
    // the recorded result instead of dispatching a second message.
    let (llm2, requests2) = ScriptedBotLlm::new(vec![
        vec![Event::ToolCall(ToolCall::new(
            "call-fresh-9",
            "send_message",
            serde_json::json!({"to": "user", "message": "first reply"}),
        ))],
        vec![Event::Text("recovery finished".to_string())],
        vec![Event::ToolCall(ToolCall::new(
            "call-second-1",
            "send_message",
            serde_json::json!({"to": "user", "message": "first reply"}),
        ))],
        vec![Event::Text("second batch finished".to_string())],
    ]);
    let restarted = new_test_service(db.clone(), dir.path(), llm2);
    restarted.start_all().await.expect("start_all");
    let bot_id = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move { db.active_bot_batch(&id).await.ok().flatten().is_none() }
    })
    .await;

    let ops = db
        .bot_operations(&bot.id, active.batch_id)
        .await
        .expect("ops");
    assert_eq!(
        ops.len(),
        1,
        "a replayed call must never re-journal into the batch"
    );
    let replies = db
        .list_bot_chat_messages(&bot.id, 20)
        .await
        .expect("messages")
        .into_iter()
        .filter(|m| m.content == "first reply")
        .count();
    assert_eq!(
        replies, 1,
        "the journaled send_message must not dispatch twice"
    );

    // The recovered request carries the journaled calls and their results as
    // typed assistant/tool pairs — and the batch's user message exactly once.
    let requests = requests2.lock().expect("requests").clone();
    assert!(!requests.is_empty(), "the model must see recovered context");
    let first = &requests[0];
    let user_batches = first
        .messages()
        .iter()
        .filter(|m| matches!(m, aither_core::llm::Message::User { content, .. } if content.contains("こんにちは")))
        .count();
    assert_eq!(
        user_batches, 1,
        "the batch message must not be pushed twice"
    );
    let assistant_calls = first
        .messages()
        .iter()
        .flat_map(|m| m.tool_calls().iter())
        .count();
    assert_eq!(
        assistant_calls, 1,
        "recovered op must appear as a tool call"
    );
    let tool_results = first
        .messages()
        .iter()
        .filter(|m| m.tool_call_id().is_some())
        .count();
    assert_eq!(tool_results, 1, "recovered op must include its result");
    // The turn-boundary checkpoint already carried the real tool result:
    // no synthetic recovered-actions block may be injected on top of it.
    let synthetic_blocks = first
        .messages()
        .iter()
        .filter(|m| m.content().contains("<recovered-batch-actions>"))
        .count();
    assert_eq!(
        synthetic_blocks, 0,
        "checkpointed operations must not be re-described by a synthetic block"
    );

    // The same action again inside a FRESH batch is a real new request:
    // it journals and dispatches normally.
    let (_chat, _inbox) = restarted
        .send_user_message(&bot.id, "again")
        .await
        .expect("send second message");
    let bot_id = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move {
            db.list_bot_chat_messages(&id, 20)
                .await
                .unwrap_or_default()
                .iter()
                .filter(|m| m.content == "first reply")
                .count()
                == 2
        }
    })
    .await;
    restarted.shutdown().await;
}

/// A batch interrupted mid-dispatch (operation row without a result) must
/// never be replayed through the model: it terminalizes with one visible
/// uncertainty notice, exactly once across wakes and restarts.
#[tokio::test]
async fn bot_interrupted_batch_terminalizes_once_with_notice() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ChatDb::open(&dir.path().join("history.db"))
        .await
        .expect("db");

    // Fail a batch so it stays active, then journal an unfinished call into
    // it — the state a mid-dispatch crash leaves behind.
    let (llm1, _requests1) = ScriptedBotLlm::new_fallible(vec![Err(TestLlmError)]);
    let service = new_test_service(db.clone(), dir.path(), llm1);
    let bot = service
        .create_bot(CreateBotRequest {
            name: "interrupted".to_string(),
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: BotApprovalPolicy::default(),
        })
        .await
        .expect("create bot");
    service
        .send_user_message(&bot.id, "please restart that session")
        .await
        .expect("send user message");
    let bot_id = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move { db.active_bot_batch(&id).await.ok().flatten().is_some() }
    })
    .await;
    let active = db
        .active_bot_batch(&bot.id)
        .await
        .expect("active")
        .expect("batch");
    service.shutdown().await;
    drop(service);
    db.begin_bot_operation(&bot.id, active.batch_id, "may_1_9", "create_session", "{}")
        .await
        .expect("journal unfinished op");

    // Fresh service with a recording session bridge and an empty script:
    // recovery must terminalize without ever calling the model.
    let sessions = Arc::new(RecordingSessionBridge {
        db: db.clone(),
        created: Arc::new(Mutex::new(Vec::new())),
        stopped: Arc::new(Mutex::new(Vec::new())),
    });
    let created = sessions.created.clone();
    let (llm2, requests2) = ScriptedBotLlm::new(vec![]);
    let restarted = BotService::new(BotServiceDeps {
        db: db.clone(),
        may_dir: dir.path().to_path_buf(),
        model_factory: Arc::new(FixedBotModelFactory { llm: llm2 }),
        curator_factory: Arc::new(ScriptedCuratorFactory {
            fail_first_invariant: false,
        }),
        delegate_runner: Arc::new(NoopDelegateRunner),
        search_backend: MemoryCollections::default(),
        sessions,
        runtime_service: None,
        notifications: None,
        sleep: None,
        ui_event_bus: UiEventBus::new(),
        publish_event: Arc::new(|_| {}),
    });
    restarted.start_all().await.expect("start_all");

    let bot_id = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move {
            db.list_bot_chat_messages(&id, 20)
                .await
                .unwrap_or_default()
                .iter()
                .any(|m| m.content.contains("results are unknown"))
        }
    })
    .await;

    assert!(
        db.active_bot_batch(&bot.id)
            .await
            .expect("active")
            .is_none(),
        "the interrupted batch must be terminalized"
    );
    assert!(
        created.lock().expect("created").is_empty(),
        "an unfinished call must never be dispatched"
    );
    assert!(
        requests2.lock().expect("requests").is_empty(),
        "terminalization must not replay the batch through the model"
    );

    // Further wakes and a restart repeat neither the notice nor the recovery.
    restarted.wake_bot(&bot.id);
    restarted.shutdown().await;
    drop(restarted);
    let (llm3, requests3) =
        ScriptedBotLlm::new(vec![vec![Event::Text("fresh answer".to_string())]]);
    let third = new_test_service(db.clone(), dir.path(), llm3);
    third.start_all().await.expect("start_all");

    // The next user message starts a normal new batch; the model request for
    // it carries the persisted interruption warning, so no background wake
    // silently re-runs the recorded work.
    third
        .send_user_message(&bot.id, "fresh question")
        .await
        .expect("send follow-up");
    wait_until(|| {
        let requests = requests3.clone();
        async move { !requests.lock().expect("requests").is_empty() }
    })
    .await;
    let bot_id = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move { db.active_bot_batch(&id).await.ok().flatten().is_none() }
    })
    .await;

    let notices: Vec<_> = db
        .list_bot_chat_messages(&bot.id, 20)
        .await
        .expect("messages")
        .into_iter()
        .filter(|m| m.content.contains("results are unknown"))
        .collect();
    assert_eq!(notices.len(), 1, "the notice must appear exactly once");
    let notice = &notices[0];
    assert!(notice.content.contains("create_session"));
    assert!(notice.content.contains("may_1_9"));
    assert!(notice.content.contains("not be retried"));

    // The restored context carries the interruption warning verbatim.
    let request = requests3.lock().expect("requests")[0].clone();
    let carries_warning = request
        .messages()
        .iter()
        .any(|message| message.content().contains("<interrupted-batch-notice>"));
    assert!(
        carries_warning,
        "the next model request must contain the persisted interruption warning"
    );
    third.shutdown().await;
}

/// Rapid disable/enable churn on a blocked run must leave exactly one live
/// loop owning the durable batch — never two tasks racing the same bot.
#[tokio::test]
async fn bot_disable_enable_keeps_single_loop_and_durable_batch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ChatDb::open(&dir.path().join("history.db"))
        .await
        .expect("db");
    let (llm, entered) = BlockingBotLlm::new();
    let requests = llm.requests.clone();
    let service = new_test_service(db.clone(), dir.path(), llm);
    let bot = service
        .create_bot(CreateBotRequest {
            name: "racy".to_string(),
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: BotApprovalPolicy::default(),
        })
        .await
        .expect("create bot");
    service
        .send_user_message(&bot.id, "long job")
        .await
        .expect("send user message");

    let _ = tokio::time::timeout(Duration::from_secs(5), entered.recv())
        .await
        .expect("first drive reaches the model");
    assert_eq!(requests.lock().expect("requests").len(), 1);
    let batch = db
        .active_bot_batch(&bot.id)
        .await
        .expect("active")
        .expect("batch begun");

    // Rapid churn: each disable joins the blocked drive; each enable starts
    // exactly one replacement loop — awaited via its actual model entry.
    for _ in 0..3 {
        service
            .update_bot(
                &bot.id,
                UpdateBotRequest {
                    enabled: Some(false),
                    ..UpdateBotRequest::default()
                },
            )
            .await
            .expect("disable");
        service
            .update_bot(
                &bot.id,
                UpdateBotRequest {
                    enabled: Some(true),
                    ..UpdateBotRequest::default()
                },
            )
            .await
            .expect("enable");
        let _ = tokio::time::timeout(Duration::from_secs(5), entered.recv())
            .await
            .expect("replacement drive reaches the model");
    }
    // Exactly one loop ever owns the batch: one drive per enable — the batch
    // stays durably active, never duplicated.
    assert_eq!(
        requests.lock().expect("requests").len(),
        4,
        "one drive per enable, never a second racing loop"
    );
    assert!(
        db.active_bot_batch(&bot.id)
            .await
            .expect("active")
            .is_some_and(|b| b.batch_id == batch.batch_id),
        "the same durable batch survives the churn"
    );

    service
        .update_bot(
            &bot.id,
            UpdateBotRequest {
                enabled: Some(false),
                ..UpdateBotRequest::default()
            },
        )
        .await
        .expect("final disable");
    // No stray loop may still reach the model once the join returned.
    assert!(
        tokio::time::timeout(Duration::from_millis(500), entered.recv())
            .await
            .is_err(),
        "no further drive may start after the disable join"
    );
    service.shutdown().await;
}

/// Identical calls inside one live batch are genuinely new work — dedup only
/// applies to recovered batches, never to a live run's own repeats.
#[tokio::test]
async fn bot_repeated_identical_calls_in_one_batch_both_dispatch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ChatDb::open(&dir.path().join("history.db"))
        .await
        .expect("db");
    let (llm, _requests) = ScriptedBotLlm::new(vec![
        vec![Event::ToolCall(ToolCall::new(
            "call-a",
            "send_message",
            serde_json::json!({"to": "user", "message": "same text"}),
        ))],
        vec![Event::ToolCall(ToolCall::new(
            "call-b",
            "send_message",
            serde_json::json!({"to": "user", "message": "same text"}),
        ))],
        vec![Event::Text("done".to_string())],
    ]);
    let service = new_test_service(db.clone(), dir.path(), llm);
    let bot = service
        .create_bot(CreateBotRequest {
            name: "repeater".to_string(),
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: BotApprovalPolicy::default(),
        })
        .await
        .expect("create bot");
    service
        .send_user_message(&bot.id, "ping twice")
        .await
        .expect("send user message");
    let bot_id = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move {
            db.list_bot_chat_messages(&id, 20)
                .await
                .unwrap_or_default()
                .iter()
                .filter(|m| m.content == "same text")
                .count()
                == 2
        }
    })
    .await;
    let ops = db.bot_operations(&bot.id, 1).await.expect("ops");
    assert_eq!(ops.len(), 2, "both identical calls must be journaled");
    assert_ne!(ops[0].call_id, ops[1].call_id);
    service.shutdown().await;
}

/// A journaled `create_session` must not spawn a second session when the
/// recovered batch's model repeats the identical call; a `send_message` to a
/// non-user target whose dispatch recorded an error result is also deduplicated
/// on recovery instead of re-sent.
#[tokio::test]
async fn bot_recovered_batch_does_not_duplicate_session_creation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("history.db");
    let db = ChatDb::open(&db_path).await.expect("db");

    let session_args = serde_json::json!({"prompt": "watch the queue", "title": "helper"});
    let (llm1, _requests1) = ScriptedBotLlm::new_fallible(vec![
        Ok(vec![
            Event::ToolCall(ToolCall::new(
                "call-create",
                "create_session",
                session_args.clone(),
            )),
            Event::ToolCall(ToolCall::new(
                "call-side",
                "send_message",
                serde_json::json!({"to": "missing-agent", "message": "heads-up"}),
            )),
        ]),
        Err(TestLlmError),
    ]);
    let sessions = Arc::new(RecordingSessionBridge {
        db: db.clone(),
        created: Arc::new(Mutex::new(Vec::new())),
        stopped: Arc::new(Mutex::new(Vec::new())),
    });
    let created = sessions.created.clone();
    let service = BotService::new(BotServiceDeps {
        db: db.clone(),
        may_dir: dir.path().to_path_buf(),
        model_factory: Arc::new(FixedBotModelFactory { llm: llm1 }),
        curator_factory: Arc::new(ScriptedCuratorFactory {
            fail_first_invariant: false,
        }),
        delegate_runner: Arc::new(NoopDelegateRunner),
        search_backend: MemoryCollections::default(),
        sessions: sessions.clone(),
        runtime_service: None,
        notifications: None,
        sleep: None,
        ui_event_bus: UiEventBus::new(),
        publish_event: Arc::new(|_| {}),
    });
    let bot = service
        .create_bot(CreateBotRequest {
            name: "spawner".to_string(),
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: BotApprovalPolicy::default(),
        })
        .await
        .expect("create bot");
    service
        .send_user_message(&bot.id, "spin up a worker and tell someone")
        .await
        .expect("send user message");
    let bot_id = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move {
            let Some(batch) = db.active_bot_batch(&id).await.ok().flatten() else {
                return false;
            };
            db.bot_operations(&id, batch.batch_id)
                .await
                .is_ok_and(|ops| ops.len() == 2 && ops.iter().all(|op| op.result_json.is_some()))
        }
    })
    .await;
    assert_eq!(created.lock().expect("created").len(), 1);
    service.shutdown().await;
    drop(service);
    drop(db);
    let db = ChatDb::open(&db_path).await.expect("reopen db");

    // Recovery: the model repeats both identical calls under fresh provider
    // ids; both must collapse onto the journaled results without dispatch.
    let (llm2, _requests2) = ScriptedBotLlm::new(vec![
        vec![
            Event::ToolCall(ToolCall::new(
                "fresh-create",
                "create_session",
                session_args,
            )),
            Event::ToolCall(ToolCall::new(
                "fresh-side",
                "send_message",
                serde_json::json!({"to": "missing-agent", "message": "heads-up"}),
            )),
        ],
        vec![Event::Text("recovery done".to_string())],
    ]);
    let restarted = BotService::new(BotServiceDeps {
        db: db.clone(),
        may_dir: dir.path().to_path_buf(),
        model_factory: Arc::new(FixedBotModelFactory { llm: llm2 }),
        curator_factory: Arc::new(ScriptedCuratorFactory {
            fail_first_invariant: false,
        }),
        delegate_runner: Arc::new(NoopDelegateRunner),
        search_backend: MemoryCollections::default(),
        sessions: sessions.clone(),
        runtime_service: None,
        notifications: None,
        sleep: None,
        ui_event_bus: UiEventBus::new(),
        publish_event: Arc::new(|_| {}),
    });
    restarted.start_all().await.expect("start_all");
    let bot_id = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move { db.active_bot_batch(&id).await.ok().flatten().is_none() }
    })
    .await;
    assert_eq!(
        created.lock().expect("created").len(),
        1,
        "the recovered batch must not create the session again"
    );
    let batch = db.bot_operations(&bot.id, 1).await.expect("ops");
    assert_eq!(
        batch.len(),
        2,
        "deduplicated calls must not journal new operations"
    );
    restarted.shutdown().await;
}

/// A `bot_operations` row that cannot be decoded must fail closed: the loop
/// reports the corrupt journal and parks with the active batch intact —
/// never driving a half-guessed batch or resetting state.
#[tokio::test]
async fn bot_corrupt_operation_journal_fails_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ChatDb::open(&dir.path().join("history.db"))
        .await
        .expect("db");
    let (llm1, _requests1) = ScriptedBotLlm::new_fallible(vec![Err(TestLlmError)]);
    let service = new_test_service(db.clone(), dir.path(), llm1);
    let bot = service
        .create_bot(CreateBotRequest {
            name: "corrupt".to_string(),
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: BotApprovalPolicy::default(),
        })
        .await
        .expect("create bot");
    service
        .send_user_message(&bot.id, "queued work")
        .await
        .expect("send user message");
    let bot_id = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move { db.active_bot_batch(&id).await.ok().flatten().is_some() }
    })
    .await;
    let batch_id = db
        .active_bot_batch(&bot.id)
        .await
        .expect("active")
        .expect("batch")
        .batch_id;
    service.shutdown().await;
    drop(service);
    // A row whose args JSON does not decode, finished so it enters the parse.
    db.begin_bot_operation(&bot.id, batch_id, "may_1_1", "send_message", "{not json")
        .await
        .expect("begin op");
    db.finish_bot_operation(&bot.id, batch_id, "may_1_1", "{\"text\":\"done\"}")
        .await
        .expect("finish op");

    let (llm2, requests2) =
        ScriptedBotLlm::new(vec![vec![Event::Text("never reached".to_string())]]);
    let restarted = new_test_service(db.clone(), dir.path(), llm2);
    restarted.start_all().await.expect("start_all");
    let bot_id = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move {
            db.list_bot_trace_entries(&id, 50)
                .await
                .unwrap_or_default()
                .iter()
                .any(|t| t.content.contains("journal corrupt"))
        }
    })
    .await;
    assert!(
        db.active_bot_batch(&bot.id)
            .await
            .expect("active")
            .is_some(),
        "a corrupt journal must keep the active batch for investigation"
    );
    assert!(
        requests2.lock().expect("requests").is_empty(),
        "a corrupt journal must never reach the model"
    );
    restarted.shutdown().await;
}

/// A user message arriving while a run is mid-flight gets processed without
/// any extra wake: the failed run's recovery and the fresh batch both drain
/// in one loop continuation — two wake tokens total, never a third.
#[tokio::test]
async fn bot_mid_run_message_drives_recovery_and_fresh_batch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ChatDb::open(&dir.path().join("history.db"))
        .await
        .expect("db");
    let (llm, requests) = ScriptedBotLlm::new_fallible(vec![
        // Batch 1: send_reply journaled + finished, then the model fails.
        Ok(vec![Event::ToolCall(ToolCall::new(
            "call-1",
            "send_message",
            serde_json::json!({"to": "user", "message": "first reply"}),
        ))]),
        Err(TestLlmError),
        // Recovery: identical call deduped, then a text turn completes batch 1.
        Ok(vec![Event::ToolCall(ToolCall::new(
            "call-fresh",
            "send_message",
            serde_json::json!({"to": "user", "message": "first reply"}),
        ))]),
        Ok(vec![Event::Text("recovered".to_string())]),
        // Fresh batch for the mid-run message: answer it, then finish.
        Ok(vec![Event::ToolCall(ToolCall::new(
            "call-2",
            "send_message",
            serde_json::json!({"to": "user", "message": "second reply"}),
        ))]),
        Ok(vec![Event::Text("done".to_string())]),
    ]);
    // Gate the failing turn's stream: the mid-run message then lands inside
    // a deterministic window — the request is recorded while its error has
    // not yet flowed.
    let gate = Arc::new(async_lock::Mutex::new(()));
    llm.gate_turn(2, gate.clone());
    let service = new_test_service(db.clone(), dir.path(), llm);
    let bot = service
        .create_bot(CreateBotRequest {
            name: "midrun".to_string(),
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: BotApprovalPolicy::default(),
        })
        .await
        .expect("create bot");
    let hold_turn2 = gate.lock().await;
    service
        .send_user_message(&bot.id, "first question")
        .await
        .expect("send user message");

    let reqs = requests.clone();
    wait_until(move || {
        let reqs = reqs.clone();
        async move { reqs.lock().expect("requests").len() >= 2 }
    })
    .await;
    service
        .send_user_message(&bot.id, "mid-run question")
        .await
        .expect("send mid-run message");
    drop(hold_turn2);

    // No further wakes: the loop resolves the held batch, recovers it, and
    // drains the freshly queued message in the same continuation.
    let bot_id = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move {
            db.active_bot_batch(&id).await.ok().flatten().is_none()
                && db.count_unconsumed_bot_inbox(&id).await.unwrap_or(1) == 0
        }
    })
    .await;
    let messages = db
        .list_bot_chat_messages(&bot.id, 20)
        .await
        .expect("messages");
    assert_eq!(
        messages
            .iter()
            .filter(|m| m.content == "first reply")
            .count(),
        1,
        "the journaled reply must dispatch exactly once"
    );
    assert_eq!(
        messages
            .iter()
            .filter(|m| m.content == "second reply")
            .count(),
        1,
        "the mid-run message must be answered in its own fresh batch"
    );
    service.shutdown().await;
}

/// A real `store_fact` call's journaled operation id lands verbatim as the
/// `May-Operation:` trailer of its `memory.git` provenance commit.
#[tokio::test]
async fn bot_store_fact_journal_id_lands_in_commit_trailer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ChatDb::open(&dir.path().join("history.db"))
        .await
        .expect("db");

    let (llm, requests) = ScriptedBotLlm::new(vec![
        vec![Event::ToolCall(ToolCall::new(
            "call-sf-1",
            "store_fact",
            serde_json::json!({
                "fact": "User likes Sichuan hotpot (麻辣烫), sushi (寿司) and bibimbap (비빔밥)",
                "source_time": "2026-06-20T09:00:00Z",
            }),
        ))],
        vec![Event::Text("fact queued".to_string())],
    ]);
    let service = new_test_service(db.clone(), dir.path(), llm);
    let bot = service
        .create_bot(CreateBotRequest {
            name: "memory-bot".to_string(),
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: BotApprovalPolicy::default(),
        })
        .await
        .expect("create bot");
    // Fixed-timestamp user message so the scripted source_time resolves.
    let t0: jiff::Timestamp = "2026-06-20T09:00:00Z".parse().expect("ts");
    let inbox = db
        .enqueue_bot_inbox_at(
            NewBotInboxEntry {
                bot_id: &bot.id,
                kind: BotInboxKind::UserMessage,
                sender_id: Some("user"),
                sender_name: Some("Lexo"),
                body: "I love Sichuan hotpot 麻辣烫, sushi 寿司 and bibimbap 비빔밥",
                meta_json: None,
            },
            t0,
        )
        .await
        .expect("enqueue user message");
    service.wake_bot(&bot.id);

    // Wait until the journaled store_fact op landed with its recorded result.
    let bot_id = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        let batch = inbox.id;
        async move {
            db.bot_operations(&id, batch)
                .await
                .unwrap_or_default()
                .iter()
                .any(|op| op.name == "store_fact" && op.result_json.is_some())
        }
    })
    .await;
    let paths = MayHomePaths::new(dir.path().to_path_buf()).bot_paths(&bot.id);
    let git_dir = paths.memory_git_dir();

    // The journaled call id (may_<batch>_<seq>) is the commit trailer.
    let ops = db
        .bot_operations(&bot.id, inbox.id)
        .await
        .expect("operations");
    let sf = ops
        .iter()
        .find(|op| op.name == "store_fact")
        .expect("journaled store_fact op");
    // The commit lands in memory.git before the durable finish flips the
    // queue row — wait for the acknowledgement, not only the commit.
    let op_id = sf.call_id.clone();
    let bot_id2 = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id2.clone();
        let op = op_id.clone();
        async move {
            db.bot_fact_operation(&id, &op)
                .await
                .ok()
                .flatten()
                .is_some_and(|row| row.status == "done")
        }
    })
    .await;
    let commits = crate::bot::list_memory_commits_sync(&git_dir, 10).expect("commits");
    assert_eq!(commits.len(), 1);
    assert_eq!(
        commits[0]
            .message
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty()),
        Some(format!("May-Operation: {}", sf.call_id).as_str()),
        "the commit trailer must name the journaled operation id"
    );
    let queued = db
        .bot_fact_operation(&bot.id, &sf.call_id)
        .await
        .expect("mapping")
        .expect("queue row");
    assert_eq!(queued.status, "done");
    assert_eq!(queued.commit_sha.as_deref(), Some(commits[0].sha.as_str()));
    drop(requests);
    service.shutdown().await;
}

/// A `store_fact` journaled but never result-finished while its enqueue had
/// committed durably is *not* an unknown effect: recovery re-derives the
/// recorded result from the fact-operations mapping, the batch completes
/// without an uncertainty notice, and no second queue row appears.
#[tokio::test]
async fn bot_store_fact_unfinished_op_resolves_from_durable_mapping() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ChatDb::open(&dir.path().join("history.db"))
        .await
        .expect("db");

    // Fail a batch so it stays active, then journal an unfinished store_fact
    // call whose durable enqueue mapping already exists.
    let (llm1, _requests1) = ScriptedBotLlm::new_fallible(vec![Err(TestLlmError)]);
    let service = new_test_service(db.clone(), dir.path(), llm1);
    let bot = service
        .create_bot(CreateBotRequest {
            name: "interrupted-sf".to_string(),
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: BotApprovalPolicy::default(),
        })
        .await
        .expect("create bot");
    let (_chat, inbox) = service
        .send_user_message(&bot.id, "I love 麻辣烫")
        .await
        .expect("send user message");
    let bot_id = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move { db.active_bot_batch(&id).await.ok().flatten().is_some() }
    })
    .await;
    let active = db
        .active_bot_batch(&bot.id)
        .await
        .expect("active")
        .expect("batch");
    // Stop the live loop before seeding: between the op insert and the
    // durable mapping insert a running loop would observe an unknown op and
    // terminalize the batch.
    service.shutdown().await;
    drop(service);
    db.begin_bot_operation(
        &bot.id,
        active.batch_id,
        "may_1_9",
        "store_fact",
        &serde_json::json!({
            "fact": "User likes Sichuan hotpot (麻辣烫), sushi (寿司) and bibimbap (비빔밥)",
            "source_time": inbox.ts_utc,
        })
        .to_string(),
    )
    .await
    .expect("journal unfinished op");
    let queued = db
        .enqueue_bot_store_fact(
            &bot.id,
            "may_1_9",
            "User likes Sichuan hotpot (麻辣烫), sushi (寿司) and bibimbap (비빔밥)",
            &inbox.ts_utc,
            None,
        )
        .await
        .expect("durable enqueue");

    let (llm2, _requests2) = ScriptedBotLlm::new(vec![vec![Event::Text("recovered".to_string())]]);
    let restarted = new_test_service(db.clone(), dir.path(), llm2);
    restarted.start_all().await.expect("start_all");

    let bot_id = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id.clone();
        async move { db.active_bot_batch(&id).await.ok().flatten().is_none() }
    })
    .await;

    // The batch completed — no uncertainty notice, no replayed enqueue.
    let messages = db.list_bot_chat_messages(&bot.id, 20).await.expect("chat");
    assert!(
        !messages
            .iter()
            .any(|m| m.content.contains("results are unknown")),
        "a durably enqueued store_fact is not an unknown effect"
    );
    let ops = db
        .bot_operations(&bot.id, active.batch_id)
        .await
        .expect("operations");
    let sf = ops
        .iter()
        .find(|op| op.name == "store_fact")
        .expect("store_fact op");
    let result = sf.result_json.as_deref().expect("resolved result");
    assert!(
        result.contains("Queued fact curation"),
        "the recorded result is re-derived from the mapping: {result}"
    );
    let row = db
        .bot_fact_operation(&bot.id, "may_1_9")
        .await
        .expect("mapping")
        .expect("row");
    assert_eq!(row.id, queued.id, "no duplicate queue row");
    assert_eq!(
        row.fact,
        "User likes Sichuan hotpot (麻辣烫), sushi (寿司) and bibimbap (비빔밥)"
    );

    // The single queued item commits once the curator drains it — wait for
    // the durable acknowledgement, then check history once.
    let bot_id3 = bot.id.clone();
    wait_until(|| {
        let db = db.clone();
        let id = bot_id3.clone();
        async move {
            db.bot_fact_operation(&id, "may_1_9")
                .await
                .ok()
                .flatten()
                .is_some_and(|row| row.status == "done")
        }
    })
    .await;
    let paths = MayHomePaths::new(dir.path().to_path_buf()).bot_paths(&bot.id);
    let git_dir = paths.memory_git_dir();
    let commits = crate::bot::list_memory_commits_sync(&git_dir, 10).expect("commits");
    assert_eq!(commits.len(), 1);
    assert_eq!(
        commits[0]
            .message
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty()),
        Some("May-Operation: may_1_9")
    );
    restarted.shutdown().await;
}
