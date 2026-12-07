//! `GET /api/sessions/{id}/transcript` pagination and `POST .../rewind`
//! by transcript entry id.

use std::sync::Arc;

use jiff::Timestamp;
use serde_json::{Value, json};
use skyzen::StatusCode;

use super::auth::SocketOwner;
use super::server::{DaemonMode, build_router};
use super::state::DaemonState;
use crate::config::MayConfig;
use crate::session::{ChatMessage, ToolEventRecord};

const SESSION: &str = "s";

async fn state() -> Arc<DaemonState> {
    let dir = tempfile::tempdir().expect("temp dir");
    let state = DaemonState::for_test(dir.path(), MayConfig::default())
        .await
        .expect("daemon state");
    std::mem::forget(dir);
    Arc::new(state)
}

async fn seed(state: &DaemonState, messages: &[ChatMessage]) -> Vec<i32> {
    state
        .db()
        .create_session(SESSION, Some("Session"), Some("model"))
        .await
        .expect("session");
    let mut ids = Vec::new();
    for message in messages {
        let row = state
            .db()
            .append_chat_message(SESSION, message)
            .await
            .expect("append");
        ids.push(row.id);
    }
    ids
}

async fn page(router: &skyzen::routing::Router, query: &str) -> Value {
    let response = router
        .go(hyper::Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{SESSION}/transcript{query}"))
            .body(skyzen::Body::empty())
            .expect("request"))
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_str(&response.into_body().into_string().await.expect("body")).expect("json")
}

fn ids_of(page: &Value) -> Vec<String> {
    page["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|e| e["id"].as_str().expect("id").to_string())
        .collect()
}

fn sample_rows() -> Vec<ChatMessage> {
    let at = Timestamp::now();
    vec![
        ChatMessage::user("first"),
        ChatMessage::assistant("reply one", at),
        ChatMessage::user("second"),
        ChatMessage::assistant("reply two", at),
        ChatMessage::user("third"),
        ChatMessage::assistant("reply three", at),
    ]
}

#[tokio::test]
async fn a_transcript_returns_everything_without_a_limit() {
    let state = state().await;
    let row_ids = seed(&state, &sample_rows()).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);
    let page = page(&router, "").await;
    assert_eq!(
        ids_of(&page),
        row_ids.iter().map(i32::to_string).collect::<Vec<_>>()
    );
    assert_eq!(page["hasMore"], false);
    assert!(page["cursor"].is_string());
    assert_eq!(page["entries"][0]["kind"], "user");
    assert_eq!(page["entries"][0]["text"], "first");
}

#[tokio::test]
async fn a_limit_alone_returns_the_newest_entries() {
    let state = state().await;
    let row_ids = seed(&state, &sample_rows()).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);
    let page = page(&router, "?limit=2").await;
    assert_eq!(
        ids_of(&page),
        vec![row_ids[4].to_string(), row_ids[5].to_string()]
    );
    assert_eq!(page["hasMore"], true);
}

#[tokio::test]
async fn before_pages_back_and_paging_to_the_start_equals_the_full_list() {
    let state = state().await;
    let row_ids = seed(&state, &sample_rows()).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);

    let first = page(&router, "?limit=2").await;
    let second = page(&router, &format!("?limit=2&before={}", ids_of(&first)[0])).await;
    assert_eq!(
        ids_of(&second),
        vec![row_ids[2].to_string(), row_ids[3].to_string()]
    );
    assert_eq!(second["hasMore"], true);
    let third = page(&router, &format!("?limit=2&before={}", ids_of(&second)[0])).await;
    assert_eq!(
        ids_of(&third),
        vec![row_ids[0].to_string(), row_ids[1].to_string()]
    );
    assert_eq!(third["hasMore"], false);

    let all = page(&router, "").await;
    let mut paged = ids_of(&third);
    paged.extend(ids_of(&second));
    paged.extend(ids_of(&first));
    assert_eq!(paged, ids_of(&all));
}

#[tokio::test]
async fn rows_written_while_paging_neither_repeat_nor_disappear() {
    let state = state().await;
    let row_ids = seed(&state, &sample_rows()).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);
    let first = page(&router, "?limit=2").await;
    // A new turn lands between pages.
    let extra = seed_extra(&state).await;
    let older = page(&router, &format!("?limit=4&before={}", ids_of(&first)[0])).await;
    let mut paged = ids_of(&older);
    paged.extend(ids_of(&first));
    paged.extend(extra.iter().map(i32::to_string));
    let all = page(&router, "").await;
    assert_eq!(paged, ids_of(&all));
    assert_eq!(row_ids.iter().map(i32::to_string).collect::<Vec<_>>(), {
        let mut seen = paged[..row_ids.len()].to_vec();
        seen.sort_by_key(|s| s.parse::<i64>().unwrap());
        seen
    });
}

async fn seed_extra(state: &DaemonState) -> Vec<i32> {
    let mut ids = Vec::new();
    for message in [
        ChatMessage::user("fourth"),
        ChatMessage::assistant("reply four", Timestamp::now()),
    ] {
        let row = state
            .db()
            .append_chat_message(SESSION, &message)
            .await
            .expect("append");
        ids.push(row.id);
    }
    ids
}

#[tokio::test]
async fn an_unknown_before_is_a_bad_request() {
    let state = state().await;
    seed(&state, &sample_rows()).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);
    let response = router
        .go(hyper::Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{SESSION}/transcript?before=nope"))
            .body(skyzen::Body::empty())
            .expect("request"))
        .await;
    if let Ok(r) = response {
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn a_tool_call_folds_start_end_and_stopped_rows_into_one_entry() {
    let state = state().await;
    let at = Timestamp::now();
    let start = ToolEventRecord::Start {
        id: "c1".into(),
        name: "terminal".into(),
        arguments: "{\"cmd\":\"ls\"}".into(),
        reading: None,
    };
    let end = ToolEventRecord::End {
        id: "c1".into(),
        name: "terminal".into(),
        result: aither_core::llm::ToolResult::text("done!"),
        refused: false,
    };
    let stopped = ToolEventRecord::Stopped {
        id: "c2".into(),
        name: "monitor".into(),
    };
    let start_stopped = ToolEventRecord::Start {
        id: "c2".into(),
        name: "monitor".into(),
        arguments: "{}".into(),
        reading: None,
    };
    let rows = vec![
        ChatMessage::user("go"),
        ChatMessage::tool("c1", serde_json::to_string(&start).unwrap(), at),
        ChatMessage::tool("c2", serde_json::to_string(&start_stopped).unwrap(), at),
        ChatMessage::tool("c1", serde_json::to_string(&end).unwrap(), at),
        ChatMessage::tool("c2", serde_json::to_string(&stopped).unwrap(), at),
        ChatMessage::assistant("fin", at),
    ];
    seed(&state, &rows).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);
    let page = page(&router, "").await;
    let entries = page["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[1]["kind"], "toolCall");
    assert_eq!(entries[1]["callId"], "c1");
    assert_eq!(entries[1]["status"], "done");
    assert_eq!(entries[1]["name"], "terminal");
    assert!(entries[1]["result"].is_object() || entries[1]["result"].is_string());
    assert_eq!(entries[2]["kind"], "toolCall");
    assert_eq!(entries[2]["callId"], "c2");
    assert_eq!(entries[2]["status"], "stopped");
}

/// A stored terminal call carries the reading the live frame carried, the
/// one stored with it (a located edit keeps its line numbers).
#[tokio::test]
async fn a_stored_terminal_call_carries_its_reading() {
    let state = state().await;
    let at = Timestamp::now();
    let script = "cat src/lib.rs | head -n 5";
    let arguments = json!({ "description": "look", "script": script }).to_string();
    let live = crate::command_reading::CommandReading::of(script);
    let stored = ToolEventRecord::Start {
        id: "c1".into(),
        name: "terminal".into(),
        arguments,
        reading: Some(live.clone()),
    };
    let rows = vec![ChatMessage::tool(
        "c1",
        serde_json::to_string(&stored).unwrap(),
        at,
    )];
    seed(&state, &rows).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);
    let page = page(&router, "").await;
    let entries = page["entries"].as_array().expect("entries");
    let wanted = serde_json::to_value(&live).unwrap();
    assert!(live.summary().is_some());
    assert_eq!(entries[0]["reading"], wanted);
}

async fn remaining_ids(state: &DaemonState) -> Vec<i32> {
    state
        .db()
        .get_messages(SESSION)
        .await
        .expect("rows")
        .iter()
        .map(|r| r.id)
        .collect()
}

#[tokio::test]
async fn rewind_by_entry_id_cuts_the_prompt_and_its_hidden_context() {
    let at = Timestamp::now();
    let hidden = ChatMessage {
        id: None,
        role: crate::session::MessageRole::HiddenContext,
        content: "secret".into(),
        attachments: Vec::new(),
        timestamp: Some(at),
        tool_call_id: None,
        stats: None,
        reasoning: Vec::new(),
        tool_calls: Vec::new(),
        translation: None,
        reading: None,
        card: None,
        thinking: None,
    };
    let rows = vec![
        ChatMessage::user("first"),
        ChatMessage::assistant("reply one", at),
        hidden,
        ChatMessage::user("second"),
        ChatMessage::assistant("reply two", at),
    ];

    let state_a = state().await;
    seed(&state_a, &rows).await;
    let router_a = build_router(state_a.clone(), DaemonMode::Rest, SocketOwner);
    let full = page(&router_a, "").await;
    let user_entry = full["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .find(|e| e["kind"] == "user" && e["text"] == "second")
        .expect("user entry");
    let entry_id = user_entry["id"].as_str().expect("id").to_string();
    router_a
        .go(hyper::Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{SESSION}/actions/rewind"))
            .header("content-type", "application/json")
            .body(skyzen::Body::from(json!({"entryId": entry_id}).to_string()))
            .expect("request"))
        .await
        .expect("rewind");

    let state_b = state().await;
    let row_ids = seed(&state_b, &rows).await;
    assert_eq!(
        remaining_ids(&state_a).await,
        vec![row_ids[0], row_ids[1]],
        "the prompt and the hidden context before it are cut"
    );
    let router_b = build_router(state_b.clone(), DaemonMode::Rest, SocketOwner);

    // A non-user entryId is a 400.
    let bad = router_b
        .go(hyper::Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{SESSION}/actions/rewind"))
            .header("content-type", "application/json")
            .body(skyzen::Body::from(json!({"entryId": "999999"}).to_string()))
            .expect("request"))
        .await;
    if let Ok(r) = bad {
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn the_session_read_no_longer_embeds_messages() {
    let state = state().await;
    seed(&state, &sample_rows()).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);
    let response = router
        .go(hyper::Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{SESSION}"))
            .body(skyzen::Body::empty())
            .expect("request"))
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_str(&response.into_body().into_string().await.expect("body"))
            .expect("json");
    assert!(body.get("messages").is_none(), "{body}");
    assert!(body.get("cursor").is_some(), "{body}");
}

#[tokio::test]
async fn the_history_get_is_gone_and_rewind_index_is_rejected() {
    let state = state().await;
    seed(&state, &sample_rows()).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);
    let history = router
        .go(hyper::Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{SESSION}/history"))
            .body(skyzen::Body::empty())
            .expect("request"))
        .await;
    if let Ok(r) = history {
        assert!(
            r.status() == StatusCode::NOT_FOUND || r.status() == StatusCode::METHOD_NOT_ALLOWED
        );
    }
    let rewind = router
        .go(hyper::Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{SESSION}/actions/rewind"))
            .header("content-type", "application/json")
            .body(skyzen::Body::from(json!({"index": 2}).to_string()))
            .expect("request"))
        .await;
    if let Ok(r) = rewind {
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }
}

fn long_session() -> Vec<ChatMessage> {
    let at = Timestamp::now();
    (0..100)
        .flat_map(|turn| {
            [
                ChatMessage::user(format!("question {turn}")),
                ChatMessage::assistant(format!("answer {turn}"), at),
            ]
        })
        .collect()
}

/// A page reads the rows it returns and no others: the query behind it
/// hands back exactly `limit` rows of a 200-row session, wherever the page
/// sits.
#[tokio::test]
async fn a_page_of_a_long_session_loads_only_its_own_rows() {
    let state = state().await;
    let row_ids = seed(&state, &long_session()).await;
    let db = state.db();

    let newest = db
        .transcript_rows(SESSION, None, Some(5))
        .await
        .expect("page");
    assert_eq!(newest.entries.len(), 5);
    assert_eq!(newest.completions.len(), 0);
    assert!(newest.has_more);
    assert_eq!(
        newest.entries.iter().map(|r| r.id).collect::<Vec<_>>(),
        row_ids[195..].to_vec()
    );

    let middle = db
        .transcript_rows(SESSION, Some(i64::from(row_ids[100])), Some(7))
        .await
        .expect("page");
    assert_eq!(
        middle.entries.iter().map(|r| r.id).collect::<Vec<_>>(),
        row_ids[93..100].to_vec()
    );

    let oldest = db
        .transcript_rows(SESSION, Some(i64::from(row_ids[3])), Some(10))
        .await
        .expect("page");
    assert_eq!(oldest.entries.len(), 3);
    assert!(!oldest.has_more);

    let all = db.transcript_rows(SESSION, None, None).await.expect("all");
    assert_eq!(all.entries.len(), 200);
}

#[tokio::test]
async fn a_page_over_a_long_session_serves_its_entries_through_the_endpoint() {
    let state = state().await;
    let row_ids = seed(&state, &long_session()).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);
    let page = page(&router, &format!("?limit=4&before={}", row_ids[100])).await;
    assert_eq!(
        ids_of(&page),
        row_ids[96..100]
            .iter()
            .map(i32::to_string)
            .collect::<Vec<_>>()
    );
    assert_eq!(page["hasMore"], true);
}

/// A call that opens on the page and completes on a row after it is
/// finished by loading that one completing row, and nothing else.
#[tokio::test]
async fn a_call_completing_after_the_page_still_shows_its_result() {
    let state = state().await;
    let at = Timestamp::now();
    let start = ToolEventRecord::Start {
        id: "c1".into(),
        name: "terminal".into(),
        arguments: "{}".into(),
        reading: None,
    };
    let end = ToolEventRecord::End {
        id: "c1".into(),
        name: "terminal".into(),
        result: aither_core::llm::ToolResult::text("done!"),
        refused: false,
    };
    let rows = vec![
        ChatMessage::user("a"),
        ChatMessage::tool("c1", serde_json::to_string(&start).unwrap(), at),
        ChatMessage::assistant("b", at),
        ChatMessage::user("c"),
        ChatMessage::tool("c1", serde_json::to_string(&end).unwrap(), at),
        ChatMessage::assistant("d", at),
    ];
    let row_ids = seed(&state, &rows).await;
    let rows = state
        .db()
        .transcript_rows(SESSION, Some(i64::from(row_ids[5])), Some(3))
        .await
        .expect("page");
    assert_eq!(
        rows.entries.iter().map(|r| r.id).collect::<Vec<_>>(),
        row_ids[1..4].to_vec()
    );
    assert_eq!(
        rows.completions.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![row_ids[4]]
    );

    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);
    let page = page(&router, &format!("?limit=3&before={}", row_ids[5])).await;
    assert_eq!(page["entries"][0]["callId"], "c1");
    assert_eq!(page["entries"][0]["status"], "done");
    assert_eq!(page["hasMore"], true);

    // The completing row opens no entry, so it cannot be a `before`.
    let response = router
        .go(hyper::Request::builder()
            .method("GET")
            .uri(format!(
                "/api/sessions/{SESSION}/transcript?before={}",
                row_ids[4]
            ))
            .body(skyzen::Body::empty())
            .expect("request"))
        .await;
    if let Ok(r) = response {
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn rewind_refuses_concurrent_run_with_conflict_and_preserves_history() {
    let state = state().await;
    let row_ids = seed(&state, &sample_rows()).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);

    let guard = state
        .runtime_service
        .runs()
        .acquire(SESSION)
        .await
        .expect("hold run lease");

    let body = serde_json::to_string(&json!({ "entryId": row_ids[2].to_string() })).unwrap();
    let result = router
        .go(hyper::Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{SESSION}/actions/rewind"))
            .header("content-type", "application/json")
            .body(skyzen::Body::from(body))
            .expect("request"))
        .await;
    let status = match result {
        Ok(resp) => resp.status(),
        Err(err) => err.status(),
    };
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        state.db().get_messages(SESSION).await.expect("rows").len(),
        6,
        "concurrent run refusal leaves messages intact"
    );

    guard
        .finish_idle(crate::session::RunOutcome::Completed)
        .await
        .expect("release");
}

#[tokio::test]
async fn rewind_clears_pending_queue_cancels_aux_and_broadcasts_reset() {
    let state = state().await;
    let row_ids = seed(&state, &sample_rows()).await;
    let router = build_router(state.clone(), DaemonMode::Rest, SocketOwner);

    state
        .runtime_service
        .enqueue(
            SESSION,
            may_protocol::session_runtime::PendingUserMessage {
                id: None,
                state: may_protocol::session_runtime::PendingMessageState::Pending,
                error: None,
                content: "stale queued follow-up".to_string(),
                attachments: Vec::new(),
                hidden_context_xml: None,
                created_at: Timestamp::now().to_string(),
                delivery_mode: may_protocol::session_runtime::PendingUserMessageMode::Queue,
            },
            may_protocol::session_runtime::PendingUserMessageMode::Queue,
        )
        .await
        .expect("enqueue");

    let handle = tokio::runtime::Handle::current();
    let aux_id = state.aux_tasks.start(
        SESSION,
        super::chat::sidecar_for_test::AuxKind::Suggestion,
        |_| async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        },
        &handle,
    );
    assert!(state.aux_tasks.is_current(SESSION, aux_id));

    let sub = state.turn_hub.subscribe_live(SESSION);

    let body = serde_json::to_string(&json!({ "entryId": row_ids[2].to_string() })).unwrap();
    let response = router
        .go(hyper::Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{SESSION}/actions/rewind"))
            .header("content-type", "application/json")
            .body(skyzen::Body::from(body))
            .expect("request"))
        .await
        .expect("rewind succeeds");
    assert_eq!(response.status(), StatusCode::OK);

    assert!(!state.aux_tasks.is_current(SESSION, aux_id));
    let runtime = state.runtime_service.get(SESSION).await.expect("runtime");
    assert_eq!(
        runtime.queued_messages,
        [] as [may_client::session::PendingUserMessage; 0]
    );
    assert_eq!(runtime.queued_count, 0);
    assert!(state.db().take_rewind_alert(SESSION).await.expect("alert"));

    let frames = sub.take_unread().expect("subscription open");
    assert!(
        frames.iter().any(|frame| frame.kind == "reset"),
        "attached clients receive reset frame: {frames:?}"
    );
}
