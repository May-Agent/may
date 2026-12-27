use std::str::FromStr;
use std::sync::Arc;

use skyzen::routing::Params;
use skyzen::utils::{Json, State};
use skyzen::{Error as SkyError, Result as SkyResult, StatusCode};

use crate::db::ProfileEnvironmentKind;
use crate::session::{MayHomePaths, SandboxResourceLayout, SessionStore, list_summaries_from_db};
use crate::ui_event_bus::UiEventTopics;
use aither_core::llm::{Message as LlmMessage, Role as LlmRole};

use super::error::{bad_request_error, internal_error, internal_error_message};
use super::model_resolution::{
    persist_last_effort, persist_last_model, preferred_advanced_model, resolve_default_model,
};
use super::state::DaemonState;
use super::types::{
    ApiHealth, ApiPr, ApiSession, ContextDebugMessage, CreateSessionRequest, RewindRequest,
    SessionContextDebugResponse, SessionContextWindowMetricsResponse,
    SessionContextWindowSnapshotResponse, SessionTasksPayload,
};

pub fn session_not_found_error(session_id: &str) -> SkyError {
    SkyError::msg(format!("Session {session_id} not found")).set_status(StatusCode::NOT_FOUND)
}

fn context_debug_not_found_error(session_id: &str) -> SkyError {
    SkyError::msg(format!(
        "No context debug snapshot for session {session_id}"
    ))
    .set_status(StatusCode::NOT_FOUND)
}

fn resolve_session_model(
    state: &DaemonState,
    session_id: &str,
    model: Option<String>,
) -> Result<String, skyzen::Error> {
    let config = state.config_snapshot();
    resolve_default_model(&config, model).ok_or_else(|| {
        internal_error_message(format!("no model resolved for session {session_id}"))
    })
}

fn api_session(
    state: &DaemonState,
    summary: crate::session::SessionSummary,
    model: String,
) -> ApiSession {
    let mut session = ApiSession::from_summary(summary, model);
    session.runtime = state.runtime_response(&session.id, session.runtime);
    session
}

pub async fn list_sessions(
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<Vec<ApiSession>>> {
    Ok(Json(list_api_sessions(state.as_ref()).await?))
}

pub async fn list_api_sessions(state: &DaemonState) -> Result<Vec<ApiSession>, skyzen::Error> {
    let db = state.db();
    let summaries = list_summaries_from_db(&db).await.map_err(internal_error)?;

    let config = state.config_snapshot();
    let mut sessions = Vec::with_capacity(summaries.len());
    for s in summaries {
        let model = resolve_default_model(&config, s.model.clone()).ok_or_else(|| {
            internal_error_message(format!("no model resolved for session {}", s.id.as_str()))
        })?;
        sessions.push(api_session(state, s, model));
    }

    Ok(sessions)
}

/// `POST /api/sessions/{id}/history` — append stored messages in the
/// clients' `ChatMessage` shape, for flows that inject history without a
/// turn (transcript import).
pub async fn append_session_history(
    params: Params,
    Json(body): Json<serde_json::Value>,
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<i64>> {
    let messages: Vec<crate::session::ChatMessage> =
        serde_json::from_value(body).map_err(bad_request_error)?;
    let id = params.get("id").map_err(bad_request_error)?.to_string();
    let db = state.db();
    let mut last = 0i64;
    for message in &messages {
        let row = db
            .append_chat_message(&id, message)
            .await
            .map_err(internal_error)?;
        last = i64::from(row.id);
    }
    state.notify_ui_events(UiEventTopics::PROFILE_SESSIONS);
    Ok(Json(last))
}

/// `POST /api/sessions/{id}/rewind` — delete the session's stored history
/// from the `index`-th stored row on, the truncation half of a client-side
/// rewind. Clients index it by position among the stored rows, which hidden
/// and tool rows share with the messages they see.
pub async fn rewind_inner(
    state: &Arc<DaemonState>,
    id: &str,
    req: &RewindRequest,
) -> SkyResult<Json<i64>> {
    let guard = state
        .runtime_service
        .runs()
        .acquire(id)
        .await
        .map_err(super::chat::acquire_refusal)?;
    let db = state.db();
    let wake = state.bot_service.wake_callback();
    let _ = state
        .pending_transcripts
        .flush_session(&db, id, &wake)
        .await;

    let rows = match db.get_messages(id).await {
        Ok(rows) => rows,
        Err(error) => {
            let _ = guard.finish_idle(crate::session::RunOutcome::Failed).await;
            return Err(internal_error(error));
        }
    };
    let resolved = async {
        let history = crate::session::load_history_from_db(&db, id)
            .await
            .map_err(internal_error)?;
        let entries = super::transcript::build_entries(history.messages());
        let cut_index = super::transcript::entry_cut_index(&rows, &entries, &req.entry_id)?;
        let user_message_id = req
            .entry_id
            .parse::<i64>()
            .map_err(|_| bad_request_error("unknown `entryId`"))?;
        let Some(row) = rows.get(cut_index) else {
            return Err(bad_request_error("rewind index out of range"));
        };
        Ok((i64::from(row.id), user_message_id))
    }
    .await;
    let (cut_id, user_message_id) = match resolved {
        Ok(pair) => pair,
        Err(error) => {
            let _ = guard.finish_idle(crate::session::RunOutcome::Failed).await;
            return Err(error);
        }
    };

    state.parked_agents.evict_and_wait(id).await;
    super::chat::suggest::cancel(state, id);
    super::chat::recap::unarm(state, id);
    state.session_background.rewind(id, user_message_id).await;

    if let Err(error) = db
        .rewind_session_from(guard.fence(), cut_id, user_message_id)
        .await
    {
        let _ = guard.finish_idle(crate::session::RunOutcome::Failed).await;
        return Err(internal_error(error));
    }

    // The audit log is append-only: every PR this session opened keeps a
    // `rewound` event so its history records that the conversation was
    // cut back while the proposal itself still stands.
    let mut touched_prs = false;
    if let Ok(prs) = db.list_session_prs(id).await {
        let detail = format!("history rewound to message {cut_id}");
        for pr in prs {
            touched_prs = true;
            let _ = db
                .add_pr_event(pr.id, "rewound", id, "user", None, Some(&detail))
                .await;
        }
    }

    let _ = guard
        .finish_idle(crate::session::RunOutcome::Completed)
        .await;
    state.session_background.record_now().await;
    state.turn_hub.reset(id);
    state.publish_session_change(id, super::session_events::SessionChange::Runtime);
    state.publish_session_change(id, super::session_events::SessionChange::Background);
    if touched_prs {
        state.publish_session_change(id, super::session_events::SessionChange::Prs);
    }
    state.notify_ui_events(UiEventTopics::PROFILE_SESSIONS);
    Ok(Json(cut_id))
}

/// `POST /api/sessions/{id}/issues/lookup` — resolve the session's issue
/// store and return a brief per requested number; misses yield `null`
/// titles, matching the client's degraded rendering.
pub async fn lookup_issues(
    params: Params,
    Json(body): Json<serde_json::Value>,
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<skyzen::Response> {
    #[derive(serde::Deserialize)]
    struct LookupRequest {
        numbers: Vec<i64>,
    }
    let req: LookupRequest = serde_json::from_value(body).map_err(bad_request_error)?;
    let id = params.get("id").map_err(bad_request_error)?.to_string();
    let briefs = issue_briefs(&state, &id, req.numbers).await?;
    super::error::json_ok_response(&briefs)
}

/// The issues `session_issues` reports for `session_id`: its tasks' linked
/// issues that the store could look up.
pub async fn linked_issue_briefs(
    state: &DaemonState,
    session_id: &str,
    paths: &crate::session::SessionPaths,
) -> SkyResult<Vec<may_protocol::issue_brief::IssueBrief>> {
    let content = paths.tasks_content().await.map_err(internal_error)?;
    let numbers = content.as_deref().map_or_default(|content| {
        may_protocol::issue_brief::linked_issues(&crate::task_rows::task_rows(content))
    });
    let mut briefs = issue_briefs(state, session_id, numbers).await?;
    // A failed lookup says nothing new; the client keeps what it shows.
    briefs.retain(|brief| brief.title.is_some());
    Ok(briefs)
}

/// One brief per requested number from the session's issue store; a miss
/// yields a `null` title.
async fn issue_briefs(
    state: &DaemonState,
    id: &str,
    numbers: Vec<i64>,
) -> SkyResult<Vec<may_protocol::issue_brief::IssueBrief>> {
    use crate::issue::IssueStore as _;
    let id = id.to_string();
    let db = state.db();
    let session = db
        .get_session(&id)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| session_not_found_error(&id))?;
    let cwd = crate::session::SessionDirectory::of(&session, &state.may_dir).into_path();
    let store = SessionStore::new(MayHomePaths::new(state.may_dir.clone()));
    let sandbox_dir = store.sandbox_dir(&id, session.profile_id.as_deref());
    let workspace_config = crate::session::SessionPaths::new(sandbox_dir).workspace_config();
    let binding = session
        .repo
        .as_deref()
        .map(crate::session::RepoBinding::parse)
        .transpose()
        .map_err(internal_error)?;
    let may_config = state.config_snapshot();
    let forge_auth = state.forge_auth.clone();
    let issue_store = blocking::unblock(move || {
        crate::issue::resolve_bound_issue_store(
            binding.as_ref(),
            &cwd,
            &workspace_config,
            &may_config,
            &forge_auth,
            db,
        )
    })
    .await
    .map_err(internal_error)?;
    let mut briefs = Vec::with_capacity(numbers.len());
    for number in numbers {
        let brief = match issue_store.get(number).await {
            Ok(detail) => may_protocol::issue_brief::IssueBrief {
                number,
                title: Some(detail.title),
                closed: matches!(detail.state, crate::issue::IssueState::Closed),
            },
            Err(error) => unresolved_issue_brief(number, &error),
        };
        briefs.push(brief);
    }
    Ok(briefs)
}

/// The brief shown for an issue whose lookup failed; the failure goes to the
/// daemon log.
pub fn unresolved_issue_brief(
    number: i64,
    error: &dyn std::fmt::Display,
) -> may_protocol::issue_brief::IssueBrief {
    tracing::warn!(%error, number, "issue lookup failed");
    may_protocol::issue_brief::IssueBrief {
        number,
        title: None,
        closed: false,
    }
}

pub async fn get_session(
    params: Params,
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<ApiSession>> {
    let id = params.get("id").map_err(bad_request_error)?.to_string();

    // The cursor must precede every read so nothing between it and the
    // client's `?after=` subscription is lost.
    let cursor = state.session_cursor(&id);

    let db = state.db();

    let db_session = db
        .get_session(&id)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| session_not_found_error(&id))?;

    let mut summary = crate::session::SessionSummary::from(db_session);

    summary.runtime = db
        .get_session_runtime(&id)
        .await
        .map_err(internal_error)?
        .unwrap_or_default();
    let model = resolve_session_model(&state, &id, summary.model.clone())?;

    let mut session = api_session(&state, summary, model);
    session.cursor = Some(cursor);
    Ok(Json(session))
}

pub async fn get_session_context_debug(
    params: Params,
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<SessionContextDebugResponse>> {
    let id = params.get("id").map_err(bad_request_error)?.to_string();

    let db = state.db();
    let row = db
        .get_context_debug_snapshot(&id)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| context_debug_not_found_error(&id))?;
    let window_snapshot = db
        .get_session_context_snapshot(&id)
        .await
        .map_err(internal_error)?
        .map(build_window_snapshot);

    Ok(Json(SessionContextDebugResponse {
        session_id: row.session_id,
        timestamp: row.timestamp,
        model: row.model,
        provider_id: row.provider_id,
        prompt: row.prompt,
        prompt_attachments: row.prompt_attachments,
        assembled_messages: row
            .assembled_messages
            .into_iter()
            .map(|message| ContextDebugMessage {
                role: message.role,
                content: message.content,
                attachments: message.attachments,
                tool_call_id: message.tool_call_id,
                tool_call_names: message.tool_call_names,
            })
            .collect(),
        window_snapshot,
    }))
}

pub async fn get_session_tasks(
    params: Params,
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<SessionTasksPayload>> {
    let id = params.get("id").map_err(bad_request_error)?.to_string();
    let paths = super::helpers::load_session_paths(&state, &id).await?;
    let runtime = state
        .runtime_service
        .get(&id)
        .await
        .map_err(internal_error)?;
    let content = paths
        .tasks_content()
        .await
        .map_err(internal_error)?
        .unwrap_or_default();
    Ok(Json(SessionTasksPayload {
        rows: crate::task_rows::task_rows(&content),
        content,
        plan_state: runtime.plan_state,
    }))
}

/// `GET /api/sessions/{id}/repo-clones`: the session's repository clones from
/// the host's registry.
pub async fn get_session_repo_clones(
    params: Params,
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<Vec<crate::repo_clone::CloneView>>> {
    let id = params.get("id").map_err(bad_request_error)?.to_string();
    let db = state.db();
    let session = db
        .get_session(&id)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| session_not_found_error(&id))?;
    let store = SessionStore::new(MayHomePaths::new(state.may_dir.clone()));
    let paths = store.session_paths(&id, session.profile_id.as_deref());
    let repos = crate::repo_clone::SessionRepos::new(paths.root(), id, db);
    Ok(Json(repos.views().await.map_err(internal_error)?))
}

/// The session's PRs with their transition events — the sidebar's list.
pub async fn get_session_prs(
    params: Params,
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<Vec<ApiPr>>> {
    let id = params.get("id").map_err(bad_request_error)?.to_string();
    Ok(Json(
        session_prs(&state, &id).await.map_err(internal_error)?,
    ))
}

/// The session's PRs with their events and the live checks the daemon's
/// poller last read (see `pr_checks`), newest first.
pub async fn session_prs(
    state: &DaemonState,
    session_id: &str,
) -> Result<Vec<ApiPr>, crate::db::ChatDbError> {
    let rows = state
        .db()
        .list_prs_with_repo(None, Some(session_id), crate::db::PrFilter::All, false)
        .await?;
    super::prs::build_api_prs(state, rows).await
}

/// Atomically set the plan state for a session without touching task content.
///
/// Set the session's yolo switch; it applies to the next approval request.
pub async fn save_session_tasks(
    params: Params,
    Json(payload): Json<SessionTasksPayload>,
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<SessionTasksPayload>> {
    let id = params.get("id").map_err(bad_request_error)?.to_string();
    let paths = super::helpers::load_session_paths(&state, &id).await?;
    async_fs::write(paths.tasks_path(), &payload.content)
        .await
        .map_err(internal_error)?;
    let runtime = state
        .runtime_service
        .set_plan_state(&id, payload.plan_state)
        .await
        .map_err(internal_error)?;
    Ok(Json(SessionTasksPayload {
        rows: crate::task_rows::task_rows(&payload.content),
        content: payload.content,
        plan_state: runtime.plan_state,
    }))
}

fn build_window_snapshot(
    snapshot: crate::db::StoredSessionContextSnapshot,
) -> SessionContextWindowSnapshotResponse {
    let window = snapshot.checkpoint.context_window;

    SessionContextWindowSnapshotResponse {
        phase: window.phase,
        metrics: SessionContextWindowMetricsResponse::from(window.metrics),
        assembled_messages: window
            .messages
            .iter()
            .map(map_context_window_message)
            .collect(),
    }
}

fn map_context_window_message(message: &LlmMessage) -> ContextDebugMessage {
    ContextDebugMessage {
        role: map_llm_role(message.role()).to_string(),
        content: message.content().to_string(),
        attachments: message
            .attachments()
            .iter()
            .map(|attachment| attachment.url().to_string())
            .collect(),
        tool_call_id: message.tool_call_id().map(ToString::to_string),
        tool_call_names: message
            .tool_calls()
            .iter()
            .map(|call| call.name.clone())
            .collect(),
    }
}

const fn map_llm_role(role: LlmRole) -> &'static str {
    match role {
        LlmRole::User => "user",
        LlmRole::Assistant => "assistant",
        LlmRole::System => "system",
        LlmRole::Configuration => "configuration",
        LlmRole::Tool => "tool",
    }
}

/// Where a new session's name comes from.
#[derive(Debug, Clone, Copy)]
pub enum SessionName<'a> {
    /// The daemon's generator draws one.
    Generate,
    /// A client brings one the daemon issued it.
    Issued(&'a str),
    /// The daemon fronting this cloud home brings one its own generator
    /// drew, so the session has the same name on both daemons.
    Fronting(&'a str),
}

/// Creates the durable DB row and session directory layout for a profile.
///
/// Shared by the regular create-session endpoint and notification callbacks,
/// which open a fresh conversation in the originating profile.
pub async fn create_session_for_profile(
    state: &Arc<DaemonState>,
    name: SessionName<'_>,
    profile_id: Option<&str>,
    model: &str,
) -> SkyResult<String> {
    let db = state.db();
    // Every session is named by the one generator: a name a client brings
    // is one the daemon issued it and no session took yet. A cloud home's
    // sessions are named by the generator of the daemon fronting it.
    let id = match name {
        SessionName::Issued(id) => {
            if !db.session_name_unused(id).await.map_err(internal_error)? {
                return Err(bad_request_error(
                    "session name was not issued by this daemon or is already taken",
                ));
            }
            id.to_string()
        }
        SessionName::Fronting(id) => {
            if db.get_session(id).await.map_err(internal_error)?.is_some() {
                return Err(bad_request_error("session name is already taken"));
            }
            id.to_string()
        }
        SessionName::Generate => db
            .issue_session_name()
            .await
            .map_err(internal_error)?
            .to_string(),
    };
    let layout = match profile_id {
        Some(profile_id) => {
            let profile = db
                .get_profile(profile_id)
                .await
                .map_err(internal_error)?
                .ok_or_else(|| bad_request_error("profile not found"))?;
            let environment = ProfileEnvironmentKind::from_str(profile.environment.as_str())
                .map_err(internal_error)?;
            if environment == ProfileEnvironmentKind::Container {
                SandboxResourceLayout::ContainerMountPoints
            } else {
                SandboxResourceLayout::Symlinked
            }
        }
        None => SandboxResourceLayout::Symlinked,
    };
    let store = SessionStore::new(MayHomePaths::new(state.may_dir.clone()));
    store
        .create_session_dirs(&id, profile_id, layout)
        .await
        .map_err(internal_error)?;
    db.create_session_in_profile(&id, None, Some(model), profile_id)
        .await
        .map_err(internal_error)?;
    Ok(id)
}

/// `POST /api/session-names` — issues a session name for a session the
/// client creates later with `POST /api/sessions`.
pub async fn issue_session_name(
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<super::types::IssuedSessionName>> {
    let name = state
        .db()
        .issue_session_name()
        .await
        .map_err(internal_error)?;
    Ok(Json(super::types::IssuedSessionName {
        name: name.to_string(),
    }))
}

pub async fn create_session(
    fronted: super::auth::Fronted,
    Json(req): Json<CreateSessionRequest>,
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<ApiSession>> {
    let requested_profile_id = req.profile_id.clone();
    let name = match (req.id.as_deref(), fronted) {
        (Some(id), super::auth::Fronted(true)) => SessionName::Fronting(id),
        (Some(id), super::auth::Fronted(false)) => SessionName::Issued(id),
        (None, _) => SessionName::Generate,
    };
    let cloud_account = match &req.cloud {
        Some(_) => Some(cloud_account(&state, requested_profile_id.as_deref()).await?),
        None => None,
    };
    let cloud_project = match (&req.cloud, req.repo.as_deref()) {
        (Some(_), Some(spec)) => Some(cloud_repository(spec)?),
        _ => None,
    };
    let (model, default_execution_mode) = {
        let config = state.config_snapshot();
        let model = req
            .model
            .or_else(|| config.last_model.as_ref().map(ToString::to_string))
            .or_else(|| preferred_advanced_model(&config))
            .ok_or_else(|| bad_request_error("No model configured"))?;
        (model, config.experimental.default_execution_mode())
    };
    let execution_mode = req.execution_mode.unwrap_or(default_execution_mode);
    if let Some(sidekick_model) = execution_mode.sidekick_model() {
        let config = state.config_snapshot();
        if !config.provider.contains_key(sidekick_model.provider_id())
            && state
                .pushed_providers
                .get(sidekick_model.provider_id())
                .is_none()
        {
            return Err(bad_request_error(format!(
                "unknown fusion sidekick model {sidekick_model}"
            )));
        }
    }

    let resolved_profile_id = requested_profile_id
        .clone()
        .or_else(|| Some(state.default_profile_id.clone()));
    let id =
        create_session_for_profile(&state, name, resolved_profile_id.as_deref(), &model).await?;
    // A cloud session works in its codespace's workspace, never here.
    if let Some(cwd) = req
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty() && req.cloud.is_none())
    {
        state
            .db()
            .set_session_cwd(&id, cwd)
            .await
            .map_err(internal_error)?;
        let cwd_path = std::path::PathBuf::from(cwd);
        if let Some(worktree) =
            blocking::unblock(move || crate::repo_search::worktree_root(&cwd_path)).await
        {
            let _ = state.db().touch_repo_usage(&worktree).await;
        }
    }

    let resolved_repo = resolve_repo_binding_async(req.repo.clone())
        .await
        .map_err(bad_request_error)?;
    if let Some(ref repo) = resolved_repo {
        state
            .db()
            .set_session_repo(&id, Some(repo.as_str()))
            .await
            .map_err(internal_error)?;
    }

    let location = match (&req.cloud, &cloud_account) {
        (Some(cloud), Some(account)) => {
            let created = state
                .cloud_sessions
                .create(&id, account, cloud_project.as_ref(), &cloud.machine_type)
                .await;
            match created {
                Ok(location) => Some(location),
                Err(error) => {
                    // No codespace serves it: the session is not kept.
                    let _ = state.db().delete_session(&id).await;
                    return Err(bad_request_error(error.to_string()));
                }
            }
        }
        _ => None,
    };

    if !execution_mode.is_standard() {
        state
            .db()
            .set_session_execution_mode(&id, &execution_mode)
            .await
            .map_err(internal_error)?;
    }
    if let Some(fusion) = state.services.fusion() {
        fusion
            .pairs()
            .for_parent(&id)
            .set_execution_mode(execution_mode.clone());
    }

    // The model a user last chose is this machine's user's choice; a cloud
    // home's sessions carry the choice made on the fronting daemon.
    if !fronted.0 {
        persist_last_model(&state, &model)
            .await
            .map_err(internal_error)?;
    }
    state.notify_ui_events(UiEventTopics::PROFILE_SESSIONS | UiEventTopics::SESSION_RUNTIMES);

    let mut session = ApiSession::new_empty(id, model, resolved_profile_id);
    session.repo = resolved_repo;
    session.location = location;
    session.runtime.execution_mode = execution_mode;
    if req.cloud.is_none() {
        state.session_prewarms.spawn(&state, &session.id);
    }
    Ok(Json(session))
}

/// The Codespaces account `profile_id` runs cloud sessions as.
async fn cloud_account(
    state: &Arc<DaemonState>,
    profile_id: Option<&str>,
) -> SkyResult<crate::cloud::CodespacesAccount> {
    let profile_id = profile_id.unwrap_or(&state.default_profile_id);
    state
        .db()
        .profile_cloud(profile_id)
        .await
        .map_err(internal_error)?
        .codespaces
        .ok_or_else(|| {
            bad_request_error(
                "this profile has no Codespaces account; set one up with /cloud first",
            )
        })
}

/// The GitHub repository a cloud session binds: a codespace is created
/// from a GitHub repository, never a local checkout.
fn cloud_repository(spec: &str) -> SkyResult<crate::workspace::GitHubRepository> {
    let spec = spec.trim();
    spec.strip_prefix("github:")
        .unwrap_or(spec)
        .parse()
        .map_err(|_| {
            bad_request_error(format!(
                "a cloud session's repository is a GitHub repository (owner/repo), not {spec}"
            ))
        })
}

/// `POST /api/profiles/{id}/cloud/codespaces/catalog` — the machine types
/// a cloud session of the profile with the repository may start on.
pub async fn cloud_catalog(
    params: Params,
    Json(req): Json<super::types::CloudCatalogRequest>,
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<super::types::CloudCatalogResponse>> {
    let profile_id = params.get("id").map_err(bad_request_error)?.to_string();
    let account = cloud_account(&state, Some(&profile_id)).await?;
    let project = req.repo.as_deref().map(cloud_repository).transpose()?;
    let machines = state
        .cloud_sessions
        .catalog(&account, project.as_ref())
        .await
        .map_err(|error| bad_request_error(error.to_string()))?;
    Ok(Json(super::types::CloudCatalogResponse { machines }))
}

/// Normalize a repo spec into a stored binding: `owner/repo` or a
/// `github:`/`gitlab:` canonical binding binds the forge repository itself;
/// an existing path binds that repository's local identity; anything else
/// fails.
pub fn resolve_repo_binding(spec: Option<&str>) -> Result<Option<String>, String> {
    let Some(spec) = spec.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    // The stored `local:<identity>` form is the daemon's own identity format
    // for a local repository, which clients echo back from a session's group.
    if spec.starts_with("local:") {
        return crate::session::RepoBinding::parse(spec)
            .map(|binding| Some(binding.to_stored()))
            .map_err(|error| error.to_string());
    }
    // A `github:`/`gitlab:` spec is a canonical forge binding:
    // `github:owner/repo`, `github:<host>/owner/repo`,
    // `gitlab:<group/.../repo>` or `gitlab:<host>/<group/.../repo>`.
    if spec.starts_with("github:") || spec.starts_with("gitlab:") {
        return crate::session::RepoBinding::parse(spec)
            .map(|binding| Some(binding.to_stored()))
            .map_err(|error| error.to_string());
    }
    let looks_like_github = {
        let mut parts = spec.split('/');
        matches!(
            (parts.next(), parts.next(), parts.next()),
            (Some(o), Some(r), None) if !o.is_empty() && !r.is_empty() && !o.contains(' ') && !r.contains(' ')
        )
    };
    // An existing filesystem path binds the local repository identity.
    let path = std::path::Path::new(spec);
    if let Some(worktree) = crate::repo_search::worktree_root(path) {
        let key = crate::issue::repository_identity(&worktree)
            .map_err(|e| format!("repository identity: {e}"))?;
        return Ok(Some(format!("local:{}", key.display())));
    }
    if looks_like_github {
        return Ok(Some(format!("github:{spec}")));
    }
    Err(format!("invalid repo spec '{spec}'"))
}

async fn resolve_repo_binding_async(spec: Option<String>) -> Result<Option<String>, String> {
    let Some(trimmed) = spec.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.starts_with("local:") {
        return resolve_repo_binding(Some(trimmed));
    }
    blocking::unblock(move || resolve_repo_binding(spec.as_deref())).await
}

pub async fn delete_session(
    params: Params,
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<ApiHealth>> {
    let id = params.get("id").map_err(bad_request_error)?.to_string();
    let db = state.db();
    let profile_id = db
        .get_session(&id)
        .await
        .map_err(internal_error)?
        .and_then(|session| session.profile_id);
    let companions = db
        .companion_sessions_for(&id)
        .await
        .map_err(internal_error)?;
    // Live PRs of the dying session stay on record — the audit log marks
    // them `orphaned` so a later session knows to `pr adopt` before merge.
    if let Ok(prs) = db.list_session_prs(&id).await {
        for pr in prs {
            if pr.state.is_live() {
                let _ = db
                    .add_pr_event(
                        pr.id,
                        "orphaned",
                        &id,
                        "user",
                        None,
                        Some("session deleted"),
                    )
                    .await;
            }
        }
    }
    // The session's own secrets go first: a keychain failure keeps the
    // session, so the delete can be retried instead of orphaning them.
    let secrets = crate::secrets::SecretStore::new(&state.may_dir);
    let session_id = id.clone();
    blocking::unblock(move || secrets.remove_session(&session_id))
        .await
        .map_err(internal_error)?;
    // So is its codespace: a failed deletion keeps the session, so the
    // delete can be retried instead of leaving the machine running.
    state
        .cloud_sessions
        .delete(&id)
        .await
        .map_err(internal_error)?;
    db.delete_session(&id).await.map_err(internal_error)?;
    state.teardown_session_resources(&id).await;
    if let Some(fusion) = state.services.fusion() {
        fusion.pairs().remove_parent(&id);
    }
    for companion in &companions {
        state
            .teardown_session_resources(&companion.session_id)
            .await;
        state
            .runtime_service
            .forget_terminal_grants(&companion.session_id);
        state
            .runtime_service
            .forget_task_events(&companion.session_id);
        state
            .tool_environments
            .evict(&crate::session::SessionId::from_string(
                companion.session_id.as_str(),
            ));
    }
    // After the eviction, whose dropped agent sessions start closing: the
    // host waits for those closes before it ends the rest and removes the
    // session's ACP storage.
    state
        .acp_host
        .remove_session(&id)
        .await
        .map_err(internal_error)?;
    state.runtime_service.forget_terminal_grants(&id);
    state.runtime_service.forget_task_events(&id);
    state.tunnels.remove_session(&id);
    state.local_url_port_mapper.remove_session(&id);
    #[cfg(target_os = "macos")]
    if state.computer.is_running() {
        // No helper means no display to release; never launch one to say so.
        drop(
            state
                .computer
                .request(crate::computer::proto::AgentRequest::ReleaseDisplay {
                    session_id: id.clone(),
                })
                .await,
        );
    }
    state
        .tool_environments
        .evict(&crate::session::SessionId::from_string(id.as_str()));
    let store = SessionStore::new(MayHomePaths::new(state.may_dir.clone()));
    for companion in &companions {
        store
            .delete_session(&companion.session_id, profile_id.as_deref(), &db)
            .await
            .map_err(internal_error)?;
    }
    store
        .delete_session(&id, profile_id.as_deref(), &db)
        .await
        .map_err(internal_error)?;
    state.notify_ui_events(
        UiEventTopics::PROFILE_SESSIONS | UiEventTopics::SESSION_RUNTIMES | UiEventTopics::PRS,
    );
    Ok(Json(ApiHealth { ok: true }))
}

pub async fn delete_all_sessions(
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<ApiHealth>> {
    // Delete all from DB
    let db = state.db();
    state.tunnels.remove_all();
    state.local_url_port_mapper.remove_all();
    state.services.debug.shutdown_all().await;
    // Every live PR outlives its session — mark them `orphaned` first.
    if let Ok(prs) = db.list_prs(None, crate::db::PrFilter::Open).await {
        for pr in prs {
            let _ = db
                .add_pr_event(
                    pr.id,
                    "orphaned",
                    &pr.session_id,
                    "user",
                    None,
                    Some("session deleted"),
                )
                .await;
        }
    }
    let secrets = crate::secrets::SecretStore::new(&state.may_dir);
    blocking::unblock(move || secrets.remove_all_sessions())
        .await
        .map_err(internal_error)?;
    db.delete_all_sessions().await.map_err(internal_error)?;
    state
        .acp_host
        .remove_all_sessions()
        .await
        .map_err(internal_error)?;
    state.runtime_service.forget_all_terminal_grants();
    state.runtime_service.forget_all_task_events();
    state.tool_environments.evict_all();
    #[cfg(target_os = "macos")]
    {
        // One helper restart tears down every session desktop at once; the
        // wait for it to exit runs off the async thread.
        let computer = state.computer.clone();
        match tokio::task::spawn_blocking(move || computer.restart()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "computer-agent did not stop after session deletion");
            }
            Err(error) => {
                tracing::warn!(%error, "computer-agent restart task failed");
            }
        }
    }

    // Clean up filesystem session directories
    let store = SessionStore::new(MayHomePaths::new(state.may_dir.clone()));
    store
        .delete_all_session_dirs()
        .await
        .map_err(internal_error)?;
    state.notify_ui_events(
        UiEventTopics::PROFILE_SESSIONS | UiEventTopics::SESSION_RUNTIMES | UiEventTopics::PRS,
    );
    Ok(Json(ApiHealth { ok: true }))
}

/// `GET /api/sessions/{id}/queue`: the session's pending user messages —
/// the immediate one first, then queued oldest-first.
pub async fn get_session_queue(
    params: Params,
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<super::types::SessionQueueResponse>> {
    let id = params.get("id").map_err(bad_request_error)?.to_string();
    let runtime = state
        .runtime_service
        .get(&id)
        .await
        .map_err(internal_error)?;
    let mut entries = Vec::new();
    entries.extend(runtime.pending_immediate);
    entries.extend(runtime.queued_messages);
    Ok(Json(super::types::SessionQueueResponse { entries }))
}

/// `DELETE /api/sessions/{id}/queue/{entryId}`: drop one pending entry by
/// its id, whichever kind it is.
pub async fn remove_queue_entry(
    params: Params,
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<super::types::SessionRuntimeResponse>> {
    let id = params.get("id").map_err(bad_request_error)?.to_string();
    let entry_id = params
        .get("entryId")
        .map_err(bad_request_error)?
        .parse::<i64>()
        .map_err(|_| bad_request_error("queue entry id must be a number"))?;
    let runtime = state
        .runtime_service
        .remove_pending_entry(&id, entry_id)
        .await
        .map_err(|error| match error {
            crate::db::ChatDbError::RowNotFound(message) => {
                skyzen::Error::msg(message).set_status(skyzen::StatusCode::NOT_FOUND)
            }
            error => internal_error(error),
        })?;
    Ok(Json(state.runtime_response(&id, runtime)))
}

/// `PATCH /api/sessions/{id}`: apply any subset of session fields. Every
/// field is validated before anything is written; the response is the same
/// `ApiSession` `GET` returns, with a fresh `?after=` cursor.
pub async fn patch_session(
    params: Params,
    Json(req): Json<super::types::SessionPatch>,
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<ApiSession>> {
    let id = params.get("id").map_err(bad_request_error)?.to_string();
    let db = state.db();
    let session = db
        .get_session(&id)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| session_not_found_error(&id))?;

    // ── Validate everything up front: nothing is written until the whole
    // patch is known to apply. ──
    if let Some(model) = req.model.as_deref()
        && resolve_default_model(&state.config_snapshot(), Some(model.to_string())).is_none()
    {
        return Err(bad_request_error(format!("unknown model {model}")));
    }
    if let Some(sidekick_model) = req
        .execution_mode
        .as_ref()
        .and_then(crate::session::ExecutionMode::sidekick_model)
    {
        let config = state.config_snapshot();
        if !config.provider.contains_key(sidekick_model.provider_id())
            && state
                .pushed_providers
                .get(sidekick_model.provider_id())
                .is_none()
        {
            return Err(bad_request_error(format!(
                "unknown fusion sidekick model {sidekick_model}"
            )));
        }
    }
    let validated_repo_patch = match req.repo.as_ref() {
        Some(super::types::NullableStringPatch::Set(spec)) => Some(Some(
            resolve_repo_binding_async(Some(spec.clone()))
                .await
                .map_err(bad_request_error)?,
        )),
        Some(super::types::NullableStringPatch::Null) => Some(None),
        None => None,
    };
    if req.memory_off == Some(false) {
        return Err(bad_request_error(
            "memory stays off for the rest of the session once turned off",
        ));
    }
    let remember_truman_model = req.remember_truman_model;
    let remember_truman_effort = req.remember_truman_effort;
    if (remember_truman_model || remember_truman_effort)
        && !matches!(
            req.truman.as_ref(),
            Some(super::types::NullableTrumanPatch::Set(_))
        )
    {
        return Err(bad_request_error(
            "remembering Truman defaults requires a truman value",
        ));
    }
    if remember_truman_effort
        && !matches!(
            req.truman.as_ref(),
            Some(super::types::NullableTrumanPatch::Set(truman)) if truman.effort.is_some()
        )
    {
        return Err(bad_request_error(
            "rememberTrumanEffort requires a truman effort",
        ));
    }
    let next_pinned = req.pinned.unwrap_or(session.pinned);
    let next_archived = req.archived.unwrap_or(session.archived);
    let next_folder = match req.folder_id.as_ref() {
        Some(super::types::NullableStringPatch::Null) => None,
        Some(super::types::NullableStringPatch::Set(folder)) => Some(folder.clone()),
        None => session.folder_id.clone(),
    };
    if let Some(folder_id) = next_folder.as_deref() {
        if next_archived {
            return Err(bad_request_error(
                "cannot move an archived session into a pinned folder",
            ));
        }
        if !next_pinned {
            return Err(bad_request_error(
                "cannot move an unpinned session into a pinned folder",
            ));
        }
        let profile_id = session.profile_id.as_deref().ok_or_else(|| {
            super::error::internal_error_message("session has no profile for folders")
        })?;
        let folders = db.list_folders(profile_id).await.map_err(internal_error)?;
        if !folders.iter().any(|folder| folder.id == folder_id) {
            return Err(bad_request_error(format!("unknown folder {folder_id}")));
        }
    }

    // ── Apply. ──
    let list_visible_changed = req.title.is_some()
        || req.model.is_some()
        || req.reasoning_effort.is_some()
        || req.repo.is_some()
        || req.pinned.is_some()
        || req.archived.is_some()
        || req.folder_id.is_some();

    let effort_patch = req.reasoning_effort.as_ref().map(|patch| match patch {
        super::types::NullableStringPatch::Null => None,
        super::types::NullableStringPatch::Set(value) => Some(value.as_str()),
    });
    if req.title.is_some() || req.model.is_some() || effort_patch.is_some() {
        db.update_session(
            &id,
            req.title.as_deref(),
            req.model.as_deref(),
            effort_patch,
        )
        .await
        .map_err(internal_error)?;
    }
    if let Some(model) = req.model.as_deref()
        && session.model.as_deref() != Some(model)
    {
        persist_last_model(&state, model)
            .await
            .map_err(internal_error)?;
    }
    if let Some(super::types::NullableStringPatch::Set(effort)) = req.reasoning_effort.as_ref() {
        persist_last_effort(&state, effort)
            .await
            .map_err(internal_error)?;
    }
    if let Some(cwd) = req
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
    {
        db.set_session_cwd(&id, cwd).await.map_err(internal_error)?;
        let cwd_path = std::path::PathBuf::from(cwd);
        if let Some(worktree) =
            blocking::unblock(move || crate::repo_search::worktree_root(&cwd_path)).await
        {
            let _ = db.touch_repo_usage(&worktree).await;
        }
    }
    if let Some(next_repo) = validated_repo_patch {
        let next_repo = next_repo.flatten();
        db.set_session_repo(&id, next_repo.as_deref())
            .await
            .map_err(internal_error)?;
    }
    if req.non_interactive == Some(true) {
        db.set_session_non_interactive(&id)
            .await
            .map_err(internal_error)?;
        // Cancel any prewarm or parked agent built before the session turned
        // non-interactive so the next turn rebuilds with non-interactive
        // prompts, commands, and permission handlers.
        if !session.non_interactive {
            crate::chat::suggest::cancel(&state, &id);
            state.session_prewarms.cancel(&id);
            state.parked_agents.evict_and_wait(&id).await;
        }
    }
    if let Some(pinned) = req.pinned
        && pinned != session.pinned
    {
        {
            if pinned {
                db.pin_session(&id)
                    .await
                    .map_err(super::profiles::map_profile_error)?;
            } else {
                db.unpin_session(&id).await.map_err(internal_error)?;
            }
        }
    }
    if let Some(folder_patch) = req.folder_id.as_ref()
        && next_folder.as_deref() != session.folder_id.as_deref()
    {
        let target = match folder_patch {
            super::types::NullableStringPatch::Null => None,
            super::types::NullableStringPatch::Set(folder) => Some(folder.as_str()),
        };
        db.move_session_to_folder(&id, target)
            .await
            .map_err(super::profiles::map_profile_error)?;
    }
    if let Some(archived) = req.archived
        && archived != session.archived
    {
        {
            if archived {
                db.archive_session(&id).await.map_err(internal_error)?;
                state.teardown_session_resources(&id).await;
                if let Ok(companions) = db.companion_sessions_for(&id).await {
                    for companion in companions {
                        state
                            .teardown_session_resources(&companion.session_id)
                            .await;
                    }
                }
            } else {
                db.unarchive_session(&id).await.map_err(internal_error)?;
            }
        }
    }
    if let Some(yolo) = req.yolo {
        state
            .runtime_service
            .set_yolo(&id, yolo)
            .await
            .map_err(internal_error)?;
    }
    if req.memory_off == Some(true) {
        state
            .runtime_service
            .set_memory_off(&id)
            .await
            .map_err(internal_error)?;
    }
    if let Some(plan_state) = req.plan_state {
        state
            .runtime_service
            .set_plan_state(&id, plan_state)
            .await
            .map_err(internal_error)?;
    }
    if let Some(execution_mode) = req.execution_mode {
        state
            .runtime_service
            .set_execution_mode(&id, execution_mode.clone())
            .await
            .map_err(internal_error)?;
        if let Some(fusion) = state.services.fusion() {
            fusion
                .pairs()
                .for_parent(&id)
                .set_execution_mode(execution_mode);
        }
    }
    if let Some(truman_patch) = req.truman {
        let truman_state = match truman_patch {
            super::types::NullableTrumanPatch::Null => None,
            super::types::NullableTrumanPatch::Set(truman) => {
                if truman.prompt.trim().is_empty() {
                    return Err(bad_request_error("truman prompt is required"));
                }
                Some(truman)
            }
        };
        state
            .runtime_service
            .set_truman(&id, truman_state.as_ref())
            .await
            .map_err(internal_error)?;
        let truman_model = if remember_truman_model {
            truman_state.as_ref().map(|truman| truman.model.clone())
        } else {
            None
        };
        let truman_effort = if remember_truman_effort {
            truman_state.as_ref().and_then(|truman| truman.effort)
        } else {
            None
        };
        if truman_model.is_some() || truman_effort.is_some() {
            let _ = state
                .save_and_update_config(move |config| {
                    if let Some(model) = truman_model {
                        config.experimental.truman_model = Some(model);
                    }
                    if let Some(effort) = truman_effort {
                        config.experimental.truman_effort = Some(effort);
                    }
                })
                .await
                .map_err(internal_error)?;
            state.notify_ui_events(UiEventTopics::CONFIG);
        }
        state.session_prewarms.cancel(&id);
        state.parked_agents.evict_and_wait(&id).await;
        if let Ok(Some(truman_companion_id)) = db
            .companion_session_for(&id, crate::truman::TRUMAN_ROLE)
            .await
        {
            state.session_prewarms.cancel(&truman_companion_id);
            state
                .parked_agents
                .evict_and_wait(&truman_companion_id)
                .await;
        }
    }

    if list_visible_changed {
        state.notify_ui_events(UiEventTopics::PROFILE_SESSIONS);
    }

    // Respond like `get_session`: cursor first, then the fresh row.
    let cursor = state.session_cursor(&id);
    let db_session = db
        .get_session(&id)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| session_not_found_error(&id))?;
    let mut summary = crate::session::SessionSummary::from(db_session);
    summary.runtime = db
        .get_session_runtime(&id)
        .await
        .map_err(internal_error)?
        .unwrap_or_default();
    let model = resolve_session_model(&state, &id, summary.model.clone())?;
    let mut patched = api_session(&state, summary, model);
    patched.cursor = Some(cursor);
    Ok(Json(patched))
}
