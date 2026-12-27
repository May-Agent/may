//! The native `compact` tool, the pre-compaction alert and the exchanges kept
//! through compaction, in May sessions built from a saved config against a
//! scripted model server.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::idle_compaction_tests::{SESSION_MODEL, Session};
use crate::config::ContextConfig;
use crate::model_selector::ModelSelector;

/// Opening words of aither's compaction instruction.
const COMPACTION_MARKER: &str = "Your context window is being compacted";
/// The task the scripted handoff records.
const HANDOFF_TASK: &str = "HANDOFF-TASK-OF-THE-SCRIPTED-COMPACTION";
/// How long the scripted model takes to answer a turn request.
const STEP_DELAY: Duration = Duration::from_millis(150);

/// What the scripted model answers to the nth turn request.
pub(super) enum Step {
    Text(&'static str),
    Tool(&'static str, Value),
}

pub(super) fn terminal(script: &'static str) -> Step {
    Step::Tool(
        "terminal",
        json!({
            "background": false,
            "description": "Take a step",
            "script": script,
            "mode": "default",
            "raw": true,
            "timeout": 30,
            "max_lines": 20
        }),
    )
}

#[derive(Default)]
struct Traffic {
    /// Every request body, in arrival order.
    requests: Vec<String>,
    turns: usize,
    compactions: usize,
}

/// A scripted `OpenAI`-compatible server: `script` answers turn requests by
/// their index and every compaction request with a handoff.
pub(super) struct ScriptedModel {
    base_url: String,
    traffic: Arc<tokio::sync::Mutex<Traffic>>,
}

impl ScriptedModel {
    pub(super) async fn spawn(script: fn(usize) -> Step) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind scripted model server");
        let addr = listener.local_addr().expect("scripted model address");
        let traffic = Arc::new(tokio::sync::Mutex::new(Traffic::default()));
        let shared = traffic.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = shared.clone();
                tokio::spawn(async move {
                    let service =
                        service_fn(move |request| answer(request, script, shared.clone()));
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            traffic,
        }
    }

    /// Every request body the server received, in arrival order.
    pub(super) async fn requests(&self) -> Vec<String> {
        self.traffic.lock().await.requests.clone()
    }

    pub(super) async fn last_request(&self) -> String {
        self.traffic
            .lock()
            .await
            .requests
            .last()
            .expect("a request")
            .clone()
    }
}

async fn answer(
    request: Request<Incoming>,
    script: fn(usize) -> Step,
    traffic: Arc<tokio::sync::Mutex<Traffic>>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    if request.method() == Method::GET && request.uri().path().ends_with("/models") {
        let models = json!({
            "data": [{"id": SESSION_MODEL, "owned_by": "stub", "context_length": 128_000}]
        });
        return Ok(reply(
            StatusCode::OK,
            "application/json",
            models.to_string(),
        ));
    }
    let body = request
        .into_body()
        .collect()
        .await
        .expect("scripted model request body")
        .to_bytes();
    let text = String::from_utf8(body.to_vec()).expect("request is UTF-8");
    let (delay, frames) = plan(&mut *traffic.lock().await, script, &text);
    tokio::time::sleep(delay).await;
    let stream = [frames, vec!["data: [DONE]\n\n".to_string()]]
        .concat()
        .concat();
    Ok(reply(StatusCode::OK, "text/event-stream", stream))
}

/// Records `text` and decides how long the server takes and what it sends.
fn plan(traffic: &mut Traffic, script: fn(usize) -> Step, text: &str) -> (Duration, Vec<String>) {
    traffic.requests.push(text.to_string());
    {
        if text.contains(COMPACTION_MARKER) {
            traffic.compactions += 1;
            let handoff = json!({
                "current_task": HANDOFF_TASK,
                "key_decisions": [],
                "context_files": if text.contains("RESTORE-SPEC-REQUEST") {
                    json!([{"path": "spec.md", "why": "active specification"}])
                } else {
                    json!([])
                },
                "errors_fixes": [],
                "pending_work": [],
                "recovery_hints": [],
                "skills": if text.contains("RESTORE-SPEC-REQUEST") {
                    json!(["may"])
                } else {
                    json!([])
                },
            });
            (
                Duration::ZERO,
                vec![
                    chunk(&json!({"content": handoff.to_string()}), None),
                    chunk(&json!({}), Some("stop")),
                ],
            )
        } else {
            let index = traffic.turns;
            traffic.turns += 1;
            let frames = match script(index) {
                Step::Text(text) => vec![
                    chunk(&json!({"content": text}), None),
                    chunk(&json!({}), Some("stop")),
                ],
                Step::Tool(name, arguments) => vec![chunk(
                    &json!({"tool_calls": [{
                        "index": 0,
                        "id": format!("call-{index}"),
                        "function": {"name": name, "arguments": arguments.to_string()}
                    }]}),
                    Some("tool_calls"),
                )],
            };
            (STEP_DELAY, frames)
        }
    }
}

fn chunk(delta: &Value, finish: Option<&str>) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices": [{"delta": delta, "finish_reason": finish}]})
    )
}

fn reply(status: StatusCode, content_type: &'static str, body: String) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

pub(super) fn config_for(
    model: &ScriptedModel,
    context: ContextConfig,
) -> crate::config::MayConfig {
    let mut config = crate::config::MayConfig::default();
    config.provider.insert(
        "session".to_string(),
        crate::config::ProviderInstance::new(crate::config::ProviderType::Custom)
            .with_api_key("test-key")
            .with_base_url(model.base_url.clone()),
    );
    config.models.advanced = vec![may_protocol::model_selector::TierModel::from_selector(
        ModelSelector::new("session", SESSION_MODEL),
    )];
    config.last_model = Some(ModelSelector::new("session", SESSION_MODEL));
    config.context = context;
    config
}

/// Runs `prompt` to completion on top of `filler_chars` of history.
pub(super) async fn run(session: &mut Session, filler_chars: usize, prompt: &str) {
    session
        .agent
        .push_message(aither_core::llm::Message::assistant(
            "x".repeat(filler_chars),
        ));
    // A served turn reconciles the session's context before it runs.
    session.agent.sync_runtime_context().await;
    let _ = session
        .agent
        .run(prompt, [])
        .drive((), std::future::pending::<()>(), |(), _| async {
            std::ops::ControlFlow::Continue(())
        })
        .await
        .expect("the turn runs");
}

/// [`run`], then the compaction the turn's `compact` call asked for, as a
/// served turn does under `lease`.
async fn run_and_compact(
    session: &mut Session,
    lease: &crate::session::SessionRunGuard,
    filler_chars: usize,
    prompt: &str,
) {
    run(session, filler_chars, prompt).await;
    session
        .agent
        .compact_requested(
            &session.parts.db,
            lease.fence(),
            &crate::agent::CompactionReporter::silent(),
        )
        .await
        .expect("the requested compaction runs");
}

/// Holds the run lease the way a served run does, so checkpoints persist.
pub(super) async fn lease(session: &Session) -> crate::session::SessionRunGuard {
    let runtime = session.parts.runtime.clone().expect("a runtime");
    runtime
        .runs()
        .acquire(session.agent.session_id().as_str())
        .await
        .expect("the run lease is free")
}

fn compact_then_work(index: usize) -> Step {
    match index {
        0 => terminal("echo BEFORE-COMPACT"),
        1 => Step::Tool("compact", json!({})),
        _ => Step::Text("done"),
    }
}

/// The model calls `compact`, the turn ends there, the compaction runs and
/// the handoff replaces the conversation in the agent and in the persisted
/// context snapshot; the next turn starts on the compacted context.
#[tokio::test]
async fn the_compact_tool_compacts_in_the_background_and_the_handoff_is_persisted() {
    let model = ScriptedModel::spawn(compact_then_work).await;
    let mut session = Box::pin(Session::start_with_runtime(&config_for(
        &model,
        ContextConfig::default(),
    )))
    .await;
    let lease = lease(&session).await;

    run_and_compact(&mut session, &lease, 8 * 20_000, "Start the work.").await;

    let (turns, compactions) = {
        let traffic = model.traffic.lock().await;
        (traffic.turns, traffic.compactions)
    };
    assert_eq!(turns, 2, "the turn ends at the compact call");
    assert_eq!(compactions, 1, "the call starts one compaction");
    let session_id = session.agent.session_id().as_str().to_string();
    let snapshot = crate::session::load_persisted_context_snapshot(&session.parts.db, &session_id)
        .await
        .expect("the snapshot loads")
        .expect("the session persisted a snapshot");
    let persisted = serde_json::to_string(&snapshot.checkpoint).expect("checkpoint serializes");
    assert!(
        persisted.contains(HANDOFF_TASK),
        "the handoff is in the persisted snapshot: {persisted}"
    );

    run(&mut session, 0, "Continue.").await;
    let resumed = model.last_request().await;
    assert!(
        resumed.contains(HANDOFF_TASK),
        "the agent runs on the handoff"
    );
    assert!(
        !resumed.contains(&"x".repeat(1_000)),
        "the conversation before the handoff is gone"
    );
}

fn say_done(_: usize) -> Step {
    Step::Text("done")
}

/// Usage that comes within the warning distance of the auto-compact point
/// raises one alert, however many requests follow.
#[tokio::test]
async fn crossing_the_warning_distance_raises_one_alert_in_a_session() {
    let model = ScriptedModel::spawn(say_done).await;
    // Auto-compact point 40k tokens, warning at 30k, background fork at 38k.
    let context = ContextConfig {
        compact_ceiling: 40_000,
        start_distance: 2_000,
        start_max_fraction: 1.0,
        warn_distance: 10_000,
        warn_max_fraction: 1.0,
        ..ContextConfig::default()
    };
    let mut session = Box::pin(Session::start(&config_for(&model, context))).await;

    run(&mut session, 4 * 29_000, "First.").await;
    run(&mut session, 0, "Second.").await;
    run(&mut session, 0, "Third.").await;

    let last = model.last_request().await;
    assert_eq!(
        last.matches("Automatic compaction will start in about")
            .count(),
        1,
        "one alert in the window: {last}"
    );
    assert_eq!(
        model.traffic.lock().await.compactions,
        0,
        "the alert only asks"
    );
}

fn ask_then_work(index: usize) -> Step {
    match index {
        0 => terminal("ask_user --question 'Which cache layer?'"),
        1 => terminal("echo PLAIN-STEP-MARKER"),
        _ => Step::Text("done"),
    }
}

/// The `ask_user` exchange stays verbatim in the window after a compaction,
/// while an ordinary command's exchange is summarised away.
#[tokio::test]
async fn an_ask_user_exchange_survives_a_compaction() {
    let model = ScriptedModel::spawn(ask_then_work).await;
    let mut session = Box::pin(Session::start_with_runtime(&config_for(
        &model,
        ContextConfig::default(),
    )))
    .await;
    let _lease = lease(&session).await;

    run(&mut session, 8 * 20_000, "Ask and work.").await;
    session
        .agent
        .compact(None)
        .await
        .expect("the session compacts");
    run(&mut session, 0, "Continue.").await;

    let resumed = model.last_request().await;
    assert!(resumed.contains(HANDOFF_TASK), "the compaction landed");
    assert!(
        resumed.contains("ask_user --question"),
        "the ask_user call is kept: {resumed}"
    );
    assert!(
        !resumed.contains("PLAIN-STEP-MARKER"),
        "an ordinary exchange is not kept"
    );
}

fn read_make_flags(index: usize) -> Step {
    match index {
        0 => terminal("printenv MAKEFLAGS || echo jobs=none"),
        _ => Step::Text("done"),
    }
}

/// A session with SSH servers is built with the machine-wide pool like every
/// other: a local command sees the jobserver. Commands located on a server
/// run outside the pool in aither, so the servers never keep it away.
#[tokio::test]
async fn a_session_with_ssh_servers_runs_local_commands_in_the_job_pool() {
    let model = ScriptedModel::spawn(read_make_flags).await;
    let config = config_for(&model, ContextConfig::default());
    let mut session = Box::pin(Session::start(&config)).await;
    session.parts.ssh_servers = vec![crate::config::SshServerConfig {
        name: "remote".to_string(),
        target: "ssh://nobody@127.0.0.1:1".to_string(),
        platform: crate::config::SshPlatformConfig {
            os: "Linux".to_string(),
            arch: "x86_64".to_string(),
        },
    }];
    session.rebuild(&config).await;

    run(&mut session, 0, "Read the job flags.").await;

    let followup = model.last_request().await;
    assert!(
        followup.contains("--jobserver-auth=fifo:"),
        "the local command ran without the pool: {followup}"
    );
}

fn read_compact_then_recall(index: usize) -> Step {
    match index {
        // Run 1 (below start_point): read `note.txt` before compaction forks,
        // recording its stamp in UnchangedFileReads.
        // Run 2: Turn 2 runs while async WindowFilling compaction is in flight
        // -> folded into <handoff>; Turn 3 runs after compaction applies ->
        // re-reads `note.txt` without UnchangedFileReads refusal.
        0 | 3 => terminal("cat note.txt"),
        1 => Step::Text("warmed"),
        2 => terminal("echo IN-FLIGHT-POST-FORK-STEP"),
        _ => Step::Text("done"),
    }
}

/// Automatic `WindowFilling` compaction folds in-flight post-fork tool calls
/// into `<handoff>`, inlines `context_files` and `skills` into
/// `<restored_context>`, and resets `UnchangedFileReads` so post-compaction
/// file recall succeeds.
#[tokio::test]
async fn async_compaction_restores_context_folds_post_fork_and_allows_file_recall() {
    let model = ScriptedModel::spawn(read_compact_then_recall).await;
    let context = ContextConfig {
        handoff_reserve: 2_000,
        compact_ceiling: 50_000,
        start_distance: 25_000,
        start_max_fraction: 1.0,
        warn_distance: 30_000,
        warn_max_fraction: 1.0,
        ..ContextConfig::default()
    };
    let config = config_for(&model, context);
    let mut session = Box::pin(Session::start(&config)).await;
    let may_dir = session
        .agent
        .sandbox_dir()
        .parent()
        .expect("test root")
        .join(".may");
    crate::bundle::Bundle::ensure_extracted(&may_dir)
        .await
        .expect("extract bundled skills");
    session.rebuild(&config).await;
    let sandbox_dir = session.agent.sandbox_dir();
    async_fs::write(sandbox_dir.join("note.txt"), "NOTE-RECALL-PAYLOAD-99\n")
        .await
        .expect("write note.txt");
    async_fs::write(sandbox_dir.join("spec.md"), "RESTORED-SPEC-BODY-77\n")
        .await
        .expect("write spec.md");

    // First run (no filler): read `note.txt` cleanly before any compaction forks.
    run(&mut session, 0, "Inspect note.txt first.").await;

    // Second run: seed enough tokens to trigger background `WindowFilling`
    // compaction without crossing the pause point.
    run(
        &mut session,
        4 * 26_000,
        "RESTORE-SPEC-REQUEST: keep working and recall note.txt once compacted.",
    )
    .await;

    let (compactions, requests) = {
        let traffic = model.traffic.lock().await;
        (traffic.compactions, traffic.requests.clone())
    };
    assert!(compactions >= 1, "async WindowFilling compaction ran");

    let post_compact_req = requests
        .iter()
        .find(|req| !req.contains(COMPACTION_MARKER) && req.contains(HANDOFF_TASK))
        .expect("a turn request after async compaction applied");
    assert!(
        post_compact_req.contains("Activity During Compaction")
            && post_compact_req.contains("IN-FLIGHT-POST-FORK-STEP"),
        "in-flight post-fork activity must be folded into <handoff>: {post_compact_req}"
    );
    assert!(
        post_compact_req.contains("RESTORED-SPEC-BODY-77"),
        "named context_files must be restored through MayAgent's restore_roots: {post_compact_req}"
    );
    assert!(
        post_compact_req.contains("## Context and compaction"),
        "named bundled skills must be restored through MayAgent's skill_registry: {post_compact_req}"
    );

    let final_req = requests
        .last()
        .expect("final request after post-compaction recall");
    assert!(
        final_req.contains("NOTE-RECALL-PAYLOAD-99"),
        "post-compaction recall `cat note.txt` must execute instead of being refused by UnchangedFileReads: {final_req}"
    );
    assert!(
        !final_req.contains("has not changed since the last time this command read it"),
        "UnchangedFileReads must not refuse post-compaction recall: {final_req}"
    );
}

fn ask_twice_then_work(index: usize) -> Step {
    match index {
        0 => terminal("ask_user --question 'FIRST-QUESTION'"),
        1 => terminal("ask_user --question 'SECOND-QUESTION'"),
        2 => terminal("echo PLAIN-STEP-MARKER"),
        _ => Step::Text("done"),
    }
}

/// Two `ask_user` exchanges stay at their own place in the window after a
/// compaction: the first question still precedes the second, each call id
/// appears exactly in its call and its result, and the ordinary exchange
/// between them is summarised away.
#[tokio::test]
async fn kept_exchanges_stay_in_order_without_duplicate_calls() {
    let model = ScriptedModel::spawn(ask_twice_then_work).await;
    let mut session = Box::pin(Session::start_with_runtime(&config_for(
        &model,
        ContextConfig::default(),
    )))
    .await;
    let _lease = lease(&session).await;

    run(&mut session, 8 * 20_000, "Ask twice and work.").await;
    session
        .agent
        .compact(None)
        .await
        .expect("the session compacts");
    run(&mut session, 0, "Continue.").await;

    let resumed = model.last_request().await;
    assert!(resumed.contains(HANDOFF_TASK), "the compaction landed");
    let first = resumed
        .find("FIRST-QUESTION")
        .expect("the first exchange is kept");
    let second = resumed
        .find("SECOND-QUESTION")
        .expect("the second exchange is kept");
    assert!(
        first < second,
        "the kept exchanges stay in order: {resumed}"
    );
    for call in ["call-0", "call-1"] {
        assert_eq!(
            resumed.matches(call).count(),
            2,
            "{call} appears in its call and its result alone: {resumed}"
        );
    }
    assert!(
        !resumed.contains("PLAIN-STEP-MARKER"),
        "an ordinary exchange is not kept"
    );
}

/// A compaction the run itself starts when the window reaches the ceiling
/// — not a `compact` call May wraps — still keeps the `ask_user` exchange
/// in place: the marking happens when the call's outcome commits, so any
/// compaction path retains it.
#[tokio::test]
async fn an_in_run_compaction_keeps_the_ask_user_exchange_in_place() {
    let model = ScriptedModel::spawn(ask_then_work).await;
    // 38k-token start point: the turn's history crosses it inside the run.
    let context = ContextConfig {
        compact_ceiling: 40_000,
        start_distance: 2_000,
        ..ContextConfig::default()
    };
    let mut session = Box::pin(Session::start_with_runtime(&config_for(&model, context))).await;
    let _lease = lease(&session).await;

    run(&mut session, 0, "Ask and work.").await;
    session
        .agent
        .push_message(aither_core::llm::Message::assistant("x".repeat(8 * 20_000)));
    run(&mut session, 0, "Work on.").await;
    assert_eq!(
        model.traffic.lock().await.compactions,
        1,
        "the run compacted itself at the ceiling"
    );

    let resumed = model.last_request().await;
    assert!(resumed.contains(HANDOFF_TASK), "the handoff landed");
    assert!(
        resumed.contains("ask_user --question"),
        "the ask_user call survived the in-run compaction: {resumed}"
    );
    assert_eq!(
        resumed.matches("call-0").count(),
        2,
        "the kept call id is not duplicated: {resumed}"
    );
    assert!(
        !resumed.contains("PLAIN-STEP-MARKER"),
        "an ordinary exchange is not kept"
    );
}
