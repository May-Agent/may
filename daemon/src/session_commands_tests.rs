//! `PATCH /api/sessions/{id}`, `POST .../turns`, `GET|DELETE .../queue`,
//! `POST /api/interactions/{id}` and `POST .../actions/{name}` — the
//! consolidated session-command routes.

use std::sync::Arc;

use serde_json::{Value, json};
use skyzen::StatusCode;

use super::auth::SocketOwner;
use super::server::{DaemonMode, build_router};
use super::state::DaemonState;
use crate::config::{MayConfig, ProviderInstance, ProviderType};
use crate::session::ChatMessage;
use crate::ui_event_bus::UiEventTopics;

const SESSION: &str = "s";

async fn state() -> Arc<DaemonState> {
    let dir = tempfile::tempdir().expect("temp dir");
    let state = DaemonState::for_test(dir.path(), MayConfig::default())
        .await
        .expect("daemon state");
    std::mem::forget(dir);
    Arc::new(state)
}

async fn seed(state: &DaemonState) {
    seed_into(state, SESSION).await;
}

async fn seed_into(state: &DaemonState, session_id: &str) {
    if state
        .db()
        .get_profile(&state.default_profile_id)
        .await
        .expect("profile")
        .is_none()
    {
        state
            .db()
            .create_profile(crate::db::CreateProfileParams {
                id: &state.default_profile_id,
                name: "Test",
                environment: crate::db::ProfileEnvironmentKind::Local,
                slug: None,
                icon: None,
                persona: None,
                preferences: None,
                location_aware: false,
            })
            .await
            .expect("profile");
    }
    state
        .db()
        .create_session_in_profile(
            session_id,
            Some("Session"),
            Some("test-model"),
            Some(&state.default_profile_id),
        )
        .await
        .expect("session");
}

async fn call(
    router: &skyzen::routing::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = hyper::Request::builder().method(method).uri(uri);
    builder = builder.header("content-type", "application/json");
    let body = body.map_or_else(skyzen::Body::empty, |value| {
        skyzen::Body::from(serde_json::to_vec(&value).expect("body"))
    });
    let response = match router.go(builder.body(body).expect("request")).await {
        Ok(response) => response,
        Err(error) => skyzen::error_response(&*error),
    };
    let status = response.status();
    let text = response.into_body().into_string().await.expect("body");
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

#[tokio::test]
async fn an_ephemeral_sessions_execution_mode_materializes_with_the_session() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut config = MayConfig::default();
    config.provider.insert(
        "stub".to_string(),
        ProviderInstance::new(ProviderType::Custom)
            .with_api_key("test-key")
            .with_base_url("http://127.0.0.1:9"),
    );
    let state = Arc::new(
        DaemonState::for_test(dir.path(), config)
            .await
            .expect("daemon state"),
    );
    state
        .db()
        .create_profile(crate::db::CreateProfileParams {
            id: &state.default_profile_id,
            name: "Test",
            environment: crate::db::ProfileEnvironmentKind::Local,
            slug: None,
            icon: None,
            persona: None,
            preferences: None,
            location_aware: false,
        })
        .await
        .expect("default profile");
    let router = Arc::new(build_router(state.clone(), DaemonMode::Rest, SocketOwner));
    let socket_dir = tempfile::Builder::new()
        .prefix("may-it-")
        .tempdir_in("/tmp")
        .expect("socket dir");
    let socket = socket_dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket).expect("bind unix socket");
    tokio::spawn(crate::serve::serve_unix(listener, router));

    let client_dir = tempfile::tempdir().expect("client dir");
    let mut manager = may_client::session::SessionManager::at(client_dir.path().join("may"))
        .await
        .expect("session manager");
    manager.attach_daemon(may_client::client::DaemonClient::new(socket));
    manager.set_execution_mode_override(Some(crate::session::ExecutionMode::Orchestrator));
    let id = manager.issue_session_name().await.expect("issued name");
    manager
        .create_session_in_profile(id.clone(), Some("stub::lead-model".to_string()), None)
        .expect("ephemeral session");
    let mode = crate::session::ExecutionMode::Fusion {
        sidekick_model: crate::model_selector::ModelSelector::new("stub", "sidekick-model"),
    };
    manager
        .current_mut()
        .expect("current session")
        .execution_mode = Some(mode.clone());

    manager
        .ensure_persisted()
        .await
        .expect("materialize session");

    assert!(
        manager.current().is_some_and(|session| session.persisted),
        "materialization marks the session persisted"
    );
    assert_eq!(
        state
            .db()
            .session_execution_mode(id.as_str())
            .await
            .expect("persisted execution mode"),
        mode,
        "the session's own selection wins over the client-wide mode override"
    );

    let standard_id = manager.issue_session_name().await.expect("issued name");
    manager
        .create_session_in_profile(
            standard_id.clone(),
            Some("stub::lead-model".to_string()),
            None,
        )
        .expect("second ephemeral session");
    assert_eq!(
        manager
            .current()
            .and_then(|session| session.execution_mode.clone()),
        Some(crate::session::ExecutionMode::Orchestrator),
        "the client-wide override seeds the next ephemeral session"
    );
    manager
        .current_mut()
        .expect("current session")
        .execution_mode = Some(crate::session::ExecutionMode::Standard);
    manager
        .ensure_persisted()
        .await
        .expect("materialize standard session");
    assert_eq!(
        state
            .db()
            .session_execution_mode(standard_id.as_str())
            .await
            .expect("persisted execution mode"),
        crate::session::ExecutionMode::Standard,
        "an explicit Standard selection does not inherit the client-wide override"
    );
}

#[tokio::test]
async fn a_truman_patch_carries_session_choices_and_remembers_them_as_defaults() {
    let state = state().await;
    seed(&state).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);

    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({
            "truman": {
                "prompt": "A simulated world",
                "model": "openai::gpt-5"
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch body: {body}");
    assert!(body["runtime"]["truman"].get("effort").is_none());
    assert!(state.config_snapshot().experimental.truman_model.is_none());
    assert!(state.config_snapshot().experimental.truman_effort.is_none());

    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({
            "truman": {
                "prompt": "A simulated world",
                "model": "openai::gpt-5",
                "effort": "high"
            },
            "rememberTrumanEffort": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch body: {body}");
    assert_eq!(body["runtime"]["truman"]["effort"].as_str(), Some("high"));
    assert_eq!(
        state.config_snapshot().experimental.truman_effort,
        Some(aither_core::llm::model::ReasoningEffort::High)
    );
    assert!(state.config_snapshot().experimental.truman_model.is_none());

    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({
            "truman": {
                "prompt": "A simulated world",
                "model": "anthropic::claude-test",
                "effort": "high"
            },
            "rememberTrumanModel": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch body: {body}");
    assert_eq!(
        body["runtime"]["truman"]["model"].as_str(),
        Some("anthropic::claude-test")
    );
    let truman = state
        .db()
        .session_truman(SESSION)
        .await
        .expect("read truman")
        .expect("truman row");
    assert_eq!(truman.model.to_string(), "anthropic::claude-test");
    assert_eq!(
        truman.effort,
        Some(aither_core::llm::model::ReasoningEffort::High)
    );
    assert_eq!(
        state
            .config_snapshot()
            .experimental
            .truman_model
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("anthropic::claude-test")
    );
    assert_eq!(
        state.config_snapshot().experimental.truman_effort,
        Some(aither_core::llm::model::ReasoningEffort::High)
    );

    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({
            "truman": {
                "prompt": "A simulated world",
                "model": "openai::gpt-5",
                "effort": "medium"
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch body: {body}");
    assert_eq!(
        body["runtime"]["truman"]["model"].as_str(),
        Some("openai::gpt-5")
    );
    assert_eq!(
        state
            .config_snapshot()
            .experimental
            .truman_model
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("anthropic::claude-test")
    );
    assert_eq!(
        state.config_snapshot().experimental.truman_effort,
        Some(aither_core::llm::model::ReasoningEffort::High)
    );
}

#[tokio::test]
async fn remember_truman_defaults_require_a_truman_value() {
    let state = state().await;
    seed(&state).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);

    for patch in [
        json!({ "rememberTrumanModel": true }),
        json!({ "rememberTrumanEffort": true }),
        json!({ "truman": null, "rememberTrumanModel": true }),
        json!({ "truman": null, "rememberTrumanEffort": true }),
        json!({
            "truman": {
                "prompt": "A simulated world",
                "model": "openai::gpt-5"
            },
            "rememberTrumanEffort": true
        }),
    ] {
        let (status, _) = call(
            &router,
            "PATCH",
            &format!("/api/sessions/{SESSION}"),
            Some(patch),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn enabling_truman_turns_memory_off_for_the_rest_of_the_session() {
    let state = state().await;
    seed(&state).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);

    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({
            "truman": {
                "prompt": "A simulated world",
                "model": "openai::gpt-5"
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch body: {body}");
    assert_eq!(body["runtime"]["memoryOff"].as_bool(), Some(true));
    assert!(
        state
            .db()
            .session_memory_off(SESSION)
            .await
            .expect("memory off")
    );

    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({ "truman": null })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "clear body: {body}");
    assert!(body["runtime"]["truman"].is_null());
    assert_eq!(body["runtime"]["memoryOff"].as_bool(), Some(true));
    assert!(
        state
            .db()
            .session_memory_off(SESSION)
            .await
            .expect("memory stays off")
    );
}

#[tokio::test]
async fn the_truman_effort_config_endpoint_validates_and_remembers_choices() {
    let state = state().await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);

    let (status, body) = call(
        &router,
        "POST",
        "/api/config/truman-effort",
        Some(json!({ "effort": "xhigh" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "post body: {body}");
    assert_eq!(
        state.config_snapshot().experimental.truman_effort,
        Some(aither_core::llm::model::ReasoningEffort::XHigh)
    );

    let (status, _) = call(
        &router,
        "POST",
        "/api/config/truman-effort",
        Some(json!({ "effort": "impossible" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        state.config_snapshot().experimental.truman_effort,
        Some(aither_core::llm::model::ReasoningEffort::XHigh)
    );
}

#[tokio::test]
async fn a_patch_applies_every_field_and_notifies_the_list_once() {
    let state = state().await;
    seed(&state).await;
    let mut events = state.ui_event_bus.subscribe();
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);

    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({"title": "Renamed", "pinned": true, "yolo": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch body: {body}");
    assert_eq!(body["title"].as_str(), Some("Renamed"));
    assert_eq!(body["runtime"]["yolo"].as_bool(), Some(true));

    let session = state
        .db()
        .get_session(SESSION)
        .await
        .expect("db")
        .expect("row");
    assert!(session.pinned);
    assert_eq!(session.title.as_deref(), Some("Renamed"));

    let notifications: Vec<UiEventTopics> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    let list_notifications = notifications
        .iter()
        .filter(|topics| topics.contains(UiEventTopics::PROFILE_SESSIONS))
        .count();
    assert_eq!(
        list_notifications, 1,
        "one profile-sessions notify: {notifications:?}"
    );
}

#[tokio::test]
async fn an_invalid_patch_changes_nothing() {
    let state = state().await;
    seed(&state).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);

    let (status, _) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({"pinned": true, "folderId": "no-such-folder", "title": "changed?"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let session = state
        .db()
        .get_session(SESSION)
        .await
        .expect("db")
        .expect("row");
    assert_eq!(session.title.as_deref(), Some("Session"), "title unchanged");
    assert!(!session.pinned, "pin not applied");
}

#[tokio::test]
async fn a_queued_turn_appears_in_the_queue_and_deletes_by_id() {
    let state = state().await;
    seed(&state).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);

    let (status, runtime) = call(
        &router,
        "POST",
        &format!("/api/sessions/{SESSION}/turns"),
        Some(json!({"content": "later", "mode": "queue"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "turn body: {runtime}");
    assert_eq!(
        runtime["queuedCount"].as_u64(),
        Some(1),
        "queued: {runtime}"
    );

    // A follow-up spawned by the turn may claim the queued entry, so the
    // list-and-delete half runs on a second session nothing dispatched on.
    let qsession = "q";
    seed_into(&state, qsession).await;
    state
        .runtime_service
        .enqueue(
            qsession,
            crate::session::PendingUserMessage {
                id: None,
                state: crate::session::PendingMessageState::default(),
                error: None,
                content: "kept".to_string(),
                attachments: Vec::new(),
                hidden_context_xml: None,
                created_at: jiff::Timestamp::now().to_string(),
                delivery_mode: crate::session::PendingUserMessageMode::Queue,
            },
            crate::session::PendingUserMessageMode::Queue,
        )
        .await
        .expect("enqueue");

    let (status, queue) = call(
        &router,
        "GET",
        &format!("/api/sessions/{qsession}/queue"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let entries = queue["entries"].as_array().expect("entries");
    let entry_id = entries
        .iter()
        .find(|entry| entry["content"].as_str() == Some("kept"))
        .expect("kept entry")["id"]
        .as_i64()
        .expect("id");

    let (status, body) = call(
        &router,
        "DELETE",
        &format!("/api/sessions/{qsession}/queue/{entry_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "delete entry {entry_id}: {body}");

    let (_, queue) = call(
        &router,
        "GET",
        &format!("/api/sessions/{qsession}/queue"),
        None,
    )
    .await;
    assert_eq!(queue["entries"].as_array().expect("entries").len(), 0);

    let (status, _) = call(
        &router,
        "DELETE",
        &format!("/api/sessions/{qsession}/queue/99999"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn each_interaction_kind_reaches_its_approver() {
    let state = state().await;
    seed(&state).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);

    for kind in ["permission", "workspace"] {
        let (status, _) = call(
            &router,
            "POST",
            "/api/interactions/nope",
            Some(json!({"kind": kind, "approved": true})),
        )
        .await;
        assert!(
            status.is_client_error(),
            "unknown {kind} id is rejected like the old route: {status}"
        );
    }
    let (status, _) = call(
        &router,
        "POST",
        "/api/interactions/nope",
        Some(json!({"kind": "askUser", "answers": []})),
    )
    .await;
    assert!(
        status.is_client_error(),
        "unknown askUser id is rejected: {status}"
    );

    let (status, _) = call(
        &router,
        "POST",
        "/api/interactions/nope",
        Some(json!({"kind": "not-a-kind"})),
    )
    .await;
    assert!(status.is_client_error());
}

#[tokio::test]
async fn the_actions_route_dispatches_and_rejects_unknown_names() {
    let state = state().await;
    seed(&state).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);

    let (status, _) = call(
        &router,
        "POST",
        &format!("/api/sessions/{SESSION}/actions/nope"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A real action: rewind needs a user entry to cut at.
    let row = state
        .db()
        .append_chat_message(SESSION, &ChatMessage::user("prompt"))
        .await
        .expect("user row");
    let (status, body) = call(
        &router,
        "POST",
        &format!("/api/sessions/{SESSION}/actions/rewind"),
        Some(json!({"entryId": row.id.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "rewind body: {body}");
    assert_eq!(body.as_i64(), Some(i64::from(row.id)));
}

#[tokio::test]
async fn patch_memory_off_is_one_way_and_rejects_false() {
    let state = state().await;
    seed(&state).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);

    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({"memoryOff": false})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");

    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({"memoryOff": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["runtime"]["memoryOff"].as_bool(), Some(true));

    // Re-applying true stays idempotent; trying to re-enable stays rejected.
    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({"memoryOff": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["runtime"]["memoryOff"].as_bool(), Some(true));

    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({"memoryOff": false})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
}

#[tokio::test]
async fn execution_mode_persists_toggles_live_and_is_orthogonal_to_plan_state() {
    let state = state().await;
    seed(&state).await;
    let mut events = state.ui_event_bus.subscribe();
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);

    // Default session starts in standard mode.
    assert_eq!(
        state
            .db()
            .session_execution_mode(SESSION)
            .await
            .expect("db"),
        crate::session::ExecutionMode::Standard
    );

    // Enable plan draft and orchestrator mode independently.
    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({
            "planState": "draft",
            "executionMode": {"mode": "orchestrator"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["runtime"]["planState"].as_str(), Some("draft"));
    assert_eq!(
        body["runtime"]["executionMode"]["mode"].as_str(),
        Some("orchestrator")
    );
    assert_eq!(
        state
            .db()
            .session_execution_mode(SESSION)
            .await
            .expect("db"),
        crate::session::ExecutionMode::Orchestrator
    );

    // Verify SSE runtime invalidation was emitted on the unified bus.
    let notifications: Vec<UiEventTopics> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    assert!(
        notifications
            .iter()
            .any(|topics| topics.contains(UiEventTopics::SESSION_RUNTIMES)),
        "expected SESSION_RUNTIMES event: {notifications:?}"
    );

    // Switching executionMode back to standard preserves planState = draft.
    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({"executionMode": {"mode": "standard"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["runtime"]["planState"].as_str(), Some("draft"));
    assert_eq!(
        body["runtime"]["executionMode"]["mode"].as_str(),
        Some("standard")
    );

    // Switching planState to approved while re-enabling orchestrator keeps both.
    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({"executionMode": {"mode": "orchestrator"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let (status, body) = call(
        &router,
        "PATCH",
        &format!("/api/sessions/{SESSION}"),
        Some(json!({"planState": "approved"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["runtime"]["planState"].as_str(), Some("approved"));
    assert_eq!(
        body["runtime"]["executionMode"]["mode"].as_str(),
        Some("orchestrator")
    );
}

#[tokio::test]
async fn create_session_honors_experimental_default_execution_mode_and_request_override() {
    let dir = tempfile::tempdir().expect("temp dir");
    let cfg = MayConfig {
        last_model: Some("openai::gpt-5".parse().expect("selector")),
        experimental: crate::config::ExperimentalConfig {
            execution_mode: crate::config::DefaultExecutionMode::Orchestrator,
            ..Default::default()
        },
        ..Default::default()
    };
    let state = Arc::new(
        DaemonState::for_test(dir.path(), cfg)
            .await
            .expect("daemon state"),
    );
    state
        .db()
        .create_profile(crate::db::CreateProfileParams {
            id: &state.default_profile_id,
            name: "Test",
            environment: crate::db::ProfileEnvironmentKind::Local,
            slug: None,
            icon: None,
            persona: None,
            preferences: None,
            location_aware: false,
        })
        .await
        .expect("profile");
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);

    // Omitting executionMode inherits `[experimental] execution_mode = "orchestrator"`.
    let (status, body) = call(&router, "POST", "/api/sessions", Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let id = body["id"].as_str().expect("id");
    assert_eq!(
        body["runtime"]["executionMode"]["mode"].as_str(),
        Some("orchestrator")
    );
    assert_eq!(
        state.db().session_execution_mode(id).await.expect("db"),
        crate::session::ExecutionMode::Orchestrator
    );

    // Explicit `standard` overrides the config default.
    let (status, body) = call(
        &router,
        "POST",
        "/api/sessions",
        Some(json!({"executionMode": {"mode": "standard"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let std_id = body["id"].as_str().expect("id");
    assert_eq!(
        body["runtime"]["executionMode"]["mode"].as_str(),
        Some("standard")
    );
    assert_eq!(
        state.db().session_execution_mode(std_id).await.expect("db"),
        crate::session::ExecutionMode::Standard
    );
}
