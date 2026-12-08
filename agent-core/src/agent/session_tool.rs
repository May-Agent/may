use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;

use aither_core::llm::{Tool, ToolResult};
use askama::Template;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::session_find::{FindError, FindRequest, find};
use crate::db::{ChatDb, IndexedMessageRow};
use crate::repo_search::indexer::{
    IndexerError, SESSIONS_COLLECTION, SearchIndexer, parse_message_doc_id,
};
use crate::repo_search::{CollectionBackend, RepoSearchCollections};

/// Session index as the `session` command queries it.
pub type SessionSearchIndex = SearchIndexer<RepoSearchCollections>;

/// Output shape for `session search`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SessionOutputMode {
    /// Return grouped session summaries.
    Sessions,
    /// Return matching messages flat.
    Messages,
}

/// Search May sessions by what was discussed, or inspect, read and list them.
///
/// Subcommands:
/// - `session search <query> [--output-mode sessions|messages] [--session-id id] [--limit n]`
///   — semantic search over past sessions using natural language
/// - `session find <regex> [--session-id id] [--role r] [--since ts] [--until ts] [--title-contains s] [--ignore-case] [--context n] [--count] [--tools] [--limit n] [--offset n]`
///   — rule-based regex search over session history, newest first (thinking is never searched)
/// - `session inspect <session-id>` — show metadata and summary for a session
/// - `session messages <session-id> [--around <message-id>] [--context n]` — read messages
/// - `session list [--limit n] [--offset n] [--include-current] [--include-archived]`
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SessionArgs {
    /// Semantic search over past sessions using natural language.
    Search {
        /// What to find, described in natural language.
        #[schemars(extend("x-positional" = true))]
        query: Vec<String>,

        /// Output mode: `sessions` (aggregated) or `messages`.
        #[serde(default = "default_output_mode")]
        output_mode: SessionOutputMode,

        /// Max returned rows.
        #[serde(default = "default_limit")]
        limit: usize,

        /// Skip N rows after ranking.
        #[serde(default)]
        offset: usize,

        /// Filter by exact session id.
        #[serde(default)]
        session_id: Option<String>,

        /// Exclude exact session id.
        #[serde(default)]
        exclude_session_id: Option<String>,

        /// Filter by model id.
        #[serde(default)]
        model: Option<String>,

        /// Filter by exact profile id.
        #[serde(default)]
        profile_id: Option<String>,

        /// Filter by message role.
        #[serde(default)]
        role: Option<String>,

        /// Filter by timestamp >= value (RFC3339-like string).
        #[serde(default)]
        since: Option<String>,

        /// Filter by timestamp <= value (RFC3339-like string).
        #[serde(default)]
        until: Option<String>,

        /// Filter by session title contains text.
        #[serde(default)]
        title_contains: Option<String>,

        /// Include full message content in output.
        #[serde(default)]
        include_content: bool,

        /// Include current session. Default false.
        #[serde(default)]
        include_current: bool,

        /// Include archived sessions. Default false.
        #[serde(default)]
        include_archived: bool,
    },

    /// Rule-based regex search over session history, newest first.
    Find {
        /// Regular expression to match against message text.
        #[schemars(extend("x-positional" = true))]
        pattern: Vec<String>,

        /// Filter by exact session id.
        #[serde(default)]
        session_id: Option<String>,

        /// Filter by message role.
        #[serde(default)]
        role: Option<String>,

        /// Filter by timestamp >= value (RFC3339-like string).
        #[serde(default)]
        since: Option<String>,

        /// Filter by timestamp <= value (RFC3339-like string).
        #[serde(default)]
        until: Option<String>,

        /// Filter by session title contains text.
        #[serde(default)]
        title_contains: Option<String>,

        /// Match the pattern ignoring case.
        #[serde(default)]
        ignore_case: bool,

        /// Number of neighbouring messages per match.
        #[serde(default)]
        context: Option<usize>,

        /// Report matching message count per session instead of matches.
        #[serde(default)]
        count: bool,

        /// Also search tool calls and their output.
        #[serde(default)]
        tools: bool,

        /// Max returned rows (default 20, at most 200).
        #[serde(default = "default_limit")]
        limit: usize,

        /// Skip N rows.
        #[serde(default)]
        offset: usize,
    },

    /// Show metadata and summary for a session.
    Inspect {
        /// Session id to inspect.
        session_id: String,
    },

    /// Read messages from a session.
    Messages {
        /// Session id to read messages from.
        session_id: String,

        /// Return only messages around this message id instead of the whole session.
        #[serde(default)]
        around: Option<i64>,

        /// With `--around`: how many messages to return on each side. Default 3.
        #[serde(default)]
        context: Option<usize>,
    },

    /// List sessions matching optional filters.
    List {
        /// Max returned sessions.
        #[serde(default = "default_limit")]
        limit: usize,

        /// Skip N sessions.
        #[serde(default)]
        offset: usize,

        /// Include current session. Default false.
        #[serde(default)]
        include_current: bool,

        /// Include archived sessions. Default false.
        #[serde(default)]
        include_archived: bool,

        /// Filter by exact profile id.
        #[serde(default)]
        profile_id: Option<String>,

        /// Filter by model id.
        #[serde(default)]
        model: Option<String>,

        /// Filter by session title contains text.
        #[serde(default)]
        title_contains: Option<String>,

        /// Filter by timestamp >= value (RFC3339-like string).
        #[serde(default)]
        since: Option<String>,

        /// Filter by timestamp <= value (RFC3339-like string).
        #[serde(default)]
        until: Option<String>,
    },
}

const fn default_output_mode() -> SessionOutputMode {
    SessionOutputMode::Sessions
}

const fn default_limit() -> usize {
    20
}

/// `session` tool: natural-language search and inspection over session history.
#[derive(Debug, Clone)]
pub struct SessionTool {
    may_dir: PathBuf,
    current_session_id: String,
    index: Option<SessionSearchIndex>,
}

/// A `session` command failed before it could return its results.
#[derive(Debug, thiserror::Error)]
pub enum SessionToolError {
    /// The session store failed.
    #[error("database error: {0}")]
    Database(#[from] crate::db::ChatDbError),
    /// `session find` failed.
    #[error(transparent)]
    Find(#[from] FindError),
    /// `session find` was called without a pattern.
    #[error("invalid session command: missing regular expression after 'find'")]
    MissingFindPattern,
    /// The search index could not answer.
    #[error("session search is unavailable: {0}")]
    Index(#[from] IndexerError),
    /// The repository search could not answer.
    #[error("session search is unavailable: {0}")]
    RepoSearch(#[from] crate::repo_search::RepoSearchError),
    /// The session has no search index to query.
    #[error("this session has no search index")]
    NoIndex,
    /// `session search` was called without a prompt.
    #[error("invalid session command: missing prompt after 'search'")]
    MissingSearchPrompt,
    /// The search prompt was a wildcard rather than a description.
    #[error(
        "session search takes a description of what to find; use `session list` to list sessions by filters"
    )]
    WildcardQuery,
    /// The named session does not exist.
    #[error("session '{session_id}' was not found")]
    SessionNotFound {
        /// The session that was asked for.
        session_id: String,
    },
    /// The session exists but has no such message.
    #[error("session '{session_id}' has no message {message_id}")]
    MessageNotFound {
        /// The session that was asked for.
        session_id: String,
        /// The message that was asked for.
        message_id: i64,
    },
    /// The query matched only messages already in the context window.
    #[error(
        "every matching message is already present in the current context window; refine the query to recall older or other-session content"
    )]
    AllResultsAlreadyInContext,
}

#[derive(Debug, Clone)]
struct SearchDefaults {
    current_session_id: String,
}

#[derive(Debug, Clone)]
struct SessionSearchRequest {
    query: String,
    output_mode: SessionOutputMode,
    limit: usize,
    offset: usize,
    session_id: Option<String>,
    exclude_session_id: Option<String>,
    model: Option<String>,
    profile_id: Option<String>,
    role: Option<String>,
    since: Option<String>,
    until: Option<String>,
    title_contains: Option<String>,
    include_content: bool,
    include_archived: bool,
}

#[derive(Debug, Clone)]
enum SessionExecutionPlan {
    Search(SessionSearchRequest),
    Find(FindRequest),
    Inspect(SessionInspectRequest),
    Messages(SessionMessagesRequest),
    List(SessionListRequest),
}

#[derive(Debug, Clone)]
struct SessionInspectRequest {
    session_id: String,
}

#[derive(Debug, Clone)]
struct SessionMessagesRequest {
    session_id: String,
    around: Option<MessageWindow>,
}

/// The messages around one message of a session.
#[derive(Debug, Clone, Copy)]
struct MessageWindow {
    message_id: i64,
    context: usize,
}

const DEFAULT_AROUND_CONTEXT: usize = 3;

#[derive(Debug, Clone)]
struct SessionListRequest {
    limit: usize,
    offset: usize,
    include_current: bool,
    include_archived: bool,
    current_session_id: String,
    profile_id: Option<String>,
    model: Option<String>,
    title_contains: Option<String>,
    since: Option<String>,
    until: Option<String>,
}

impl SessionTool {
    /// Bind the tool to a session; `index` serves `session search`.
    #[must_use]
    pub const fn new(
        may_dir: PathBuf,
        current_session_id: String,
        index: Option<SessionSearchIndex>,
    ) -> Self {
        Self {
            may_dir,
            current_session_id,
            index,
        }
    }

    fn db_path(&self) -> PathBuf {
        self.may_dir.join("history.db")
    }

    fn build_plan(&self, args: SessionArgs) -> Result<SessionExecutionPlan, SessionToolError> {
        let defaults = SearchDefaults {
            current_session_id: self.current_session_id.clone(),
        };
        build_execution_plan(args, &defaults)
    }
}

impl Tool for SessionTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("session")
    }

    type Arguments = SessionArgs;
    type Res = ToolResult;
    type Error = SessionToolError;

    async fn call(
        &self,
        arguments: Self::Arguments,
        _cx: aither_core::llm::ToolContext,
    ) -> Result<Self::Res, Self::Error> {
        let plan = self.build_plan(arguments)?;
        execute_plan(
            self.db_path(),
            self.index.as_ref(),
            self.current_session_id.clone(),
            plan,
        )
        .await
    }
}

fn build_execution_plan(
    args: SessionArgs,
    defaults: &SearchDefaults,
) -> Result<SessionExecutionPlan, SessionToolError> {
    match args {
        SessionArgs::Search {
            query,
            output_mode,
            limit,
            offset,
            session_id,
            mut exclude_session_id,
            model,
            profile_id,
            role,
            since,
            until,
            title_contains,
            include_content,
            include_current,
            include_archived,
        } => {
            let query = query.join(" ").trim().to_string();
            if query.is_empty() {
                return Err(SessionToolError::MissingSearchPrompt);
            }
            if !include_current && exclude_session_id.is_none() {
                exclude_session_id = Some(defaults.current_session_id.clone());
            }
            Ok(SessionExecutionPlan::Search(SessionSearchRequest {
                query,
                output_mode,
                limit: limit.clamp(1, 200),
                offset,
                session_id,
                exclude_session_id,
                model,
                profile_id,
                role,
                since,
                until,
                title_contains,
                include_content,
                include_archived,
            }))
        }
        SessionArgs::Find {
            pattern,
            session_id,
            role,
            since,
            until,
            title_contains,
            ignore_case,
            context,
            count,
            tools,
            limit,
            offset,
        } => {
            let pattern = pattern.join(" ").trim().to_string();
            if pattern.is_empty() {
                return Err(SessionToolError::MissingFindPattern);
            }
            Ok(SessionExecutionPlan::Find(FindRequest {
                pattern,
                session: session_id,
                role,
                since,
                until,
                title: title_contains,
                ignore_case,
                context,
                count,
                tools,
                limit,
                offset,
            }))
        }
        SessionArgs::Inspect { session_id } => {
            Ok(SessionExecutionPlan::Inspect(SessionInspectRequest {
                session_id,
            }))
        }
        SessionArgs::Messages {
            session_id,
            around,
            context,
        } => Ok(SessionExecutionPlan::Messages(SessionMessagesRequest {
            session_id,
            around: around.map(|message_id| MessageWindow {
                message_id,
                context: context.unwrap_or(DEFAULT_AROUND_CONTEXT),
            }),
        })),
        SessionArgs::List {
            limit,
            offset,
            include_current,
            include_archived,
            profile_id,
            model,
            title_contains,
            since,
            until,
        } => Ok(SessionExecutionPlan::List(SessionListRequest {
            limit: limit.clamp(1, 200),
            offset,
            include_current,
            include_archived,
            current_session_id: defaults.current_session_id.clone(),
            profile_id,
            model,
            title_contains,
            since,
            until,
        })),
    }
}

async fn execute_plan(
    db_path: PathBuf,
    index: Option<&SessionSearchIndex>,
    current_session_id: String,
    plan: SessionExecutionPlan,
) -> Result<ToolResult, SessionToolError> {
    match plan {
        SessionExecutionPlan::Search(args) => {
            let index = index.ok_or(SessionToolError::NoIndex)?;
            execute_search(index, &current_session_id, args).await
        }
        SessionExecutionPlan::Find(request) => {
            let db = ChatDb::open(&db_path).await?;
            Ok(ToolResult::text(find(&db, request).await?))
        }
        SessionExecutionPlan::Inspect(request) => execute_inspect(db_path, request).await,
        SessionExecutionPlan::Messages(request) => execute_messages(db_path, request).await,
        SessionExecutionPlan::List(request) => execute_list(db_path, request).await,
    }
}

async fn execute_search(
    index: &SessionSearchIndex,
    current_session_id: &str,
    args: SessionSearchRequest,
) -> Result<ToolResult, SessionToolError> {
    let query = args.query.trim();
    if query.is_empty() || query == "*" {
        return Err(SessionToolError::WildcardQuery);
    }
    // Messages written since the last drain become searchable first.
    index.drain().await?;
    let hits = index.backend().search(SESSIONS_COLLECTION, query).await?;
    let ranked: Vec<(i64, f64)> = hits
        .iter()
        .filter_map(|hit| {
            parse_message_doc_id(&hit.id).map(|(_, message_id)| (message_id, hit.score))
        })
        .collect();
    let ids: Vec<i64> = ranked.iter().map(|(id, _)| *id).collect();
    let mut by_id: HashMap<i64, IndexedMessageRow> = index
        .db()
        .indexed_messages(&ids)
        .await?
        .into_iter()
        .map(|row| (row.message_id, row))
        .collect();
    let rows: Vec<SessionMatchRow> = ranked
        .into_iter()
        .filter_map(|(id, score)| {
            by_id
                .remove(&id)
                .map(|row| SessionMatchRow::from_indexed(row, score))
        })
        .filter(|row| row_matches_session_filters(row, &args))
        .collect();

    let total_matches = rows.len();
    let rows = drop_rows_already_in_context(index.db(), current_session_id, rows).await?;
    if total_matches > 0 && rows.is_empty() {
        return Err(SessionToolError::AllResultsAlreadyInContext);
    }
    Ok(finalize_rows_with_total(&rows, total_matches, &args))
}

/// Removes current-session hits whose content already appears in the exact
/// persisted context window from the latest checkpoint.
async fn drop_rows_already_in_context(
    db: &ChatDb,
    current_session_id: &str,
    rows: Vec<SessionMatchRow>,
) -> Result<Vec<SessionMatchRow>, SessionToolError> {
    if !rows.iter().any(|row| row.session_id == current_session_id) {
        return Ok(rows);
    }
    let Some(snapshot) = db.get_session_context_snapshot(current_session_id).await? else {
        return Ok(rows);
    };
    Ok(filter_rows_against_messages(
        current_session_id,
        &snapshot.checkpoint.context_window.messages,
        rows,
    ))
}

fn filter_rows_against_messages(
    current_session_id: &str,
    window: &[aither_core::llm::Message],
    rows: Vec<SessionMatchRow>,
) -> Vec<SessionMatchRow> {
    rows.into_iter()
        .filter(|row| {
            if row.session_id != current_session_id {
                return true;
            }
            let content = row.content.trim();
            content.is_empty()
                || !window
                    .iter()
                    .any(|message| message.content().contains(content))
        })
        .collect()
}

#[derive(Debug, Clone)]
struct SessionSummaryView {
    session_id: String,
    title: String,
    model: String,
    profile_id: Option<String>,
    archived: bool,
    created_at: String,
    updated_at: String,
    message_count: i32,
    preview: String,
}

impl From<crate::db::entity::sessions::Model> for SessionSummaryView {
    fn from(value: crate::db::entity::sessions::Model) -> Self {
        Self {
            session_id: value.id,
            title: value.title.unwrap_or_default(),
            model: value.model.unwrap_or_default(),
            profile_id: value.profile_id,
            archived: value.archived,
            created_at: value.created_at,
            updated_at: value.updated_at,
            message_count: value.message_count,
            preview: value.preview.unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone)]
struct SessionMessageView {
    message_id: i32,
    role: String,
    timestamp: Option<String>,
    content: String,
}

impl From<crate::db::entity::messages::Model> for SessionMessageView {
    fn from(value: crate::db::entity::messages::Model) -> Self {
        Self {
            message_id: value.id,
            role: value.role,
            timestamp: value.timestamp,
            content: value.content,
        }
    }
}

/// What the model reads for `session inspect`.
#[derive(Debug, Template)]
#[template(path = "session_inspect.txt", escape = "none")]
struct SessionInspectText {
    session: SessionSummaryView,
    final_assistant_message: Option<SessionMessageView>,
    final_user_message: Option<SessionMessageView>,
    latest_message: Option<SessionMessageView>,
}

/// What the model reads for `session messages`.
#[derive(Debug, Template)]
#[template(path = "session_messages.txt", escape = "none")]
struct SessionMessagesText {
    session: SessionSummaryView,
    messages: Vec<SessionMessageView>,
}

/// What the model reads for `session list`.
#[derive(Debug, Template)]
#[template(path = "session_list.txt", escape = "none")]
struct SessionListText {
    total_matches: usize,
    results: Vec<SessionSummaryView>,
}

/// What the model reads for a message-mode `session search`.
#[derive(Debug, Template)]
#[template(path = "session_search_messages.txt", escape = "none")]
struct SessionSearchMessagesText {
    query: String,
    total_matches: usize,
    items: Vec<MessageResult>,
}

/// What the model reads for a session-mode `session search`.
#[derive(Debug, Template)]
#[template(path = "session_search_sessions.txt", escape = "none")]
struct SessionSearchSessionsText {
    query: String,
    total_matches: usize,
    items: Vec<SessionResult>,
}

async fn execute_inspect(
    db_path: PathBuf,
    request: SessionInspectRequest,
) -> Result<ToolResult, SessionToolError> {
    let db = ChatDb::open(&db_path).await?;
    let session = db.get_session(&request.session_id).await?.ok_or_else(|| {
        SessionToolError::SessionNotFound {
            session_id: request.session_id.clone(),
        }
    })?;
    let messages = db.get_messages(&request.session_id).await?;
    let latest_message = messages.last().cloned().map(SessionMessageView::from);
    let final_assistant_message = messages
        .iter()
        .rev()
        .find(|message| message.role == "assistant")
        .cloned()
        .map(SessionMessageView::from);
    let final_user_message = messages
        .iter()
        .rev()
        .find(|message| message.role == "user")
        .cloned()
        .map(SessionMessageView::from);

    let text = SessionInspectText {
        session: SessionSummaryView::from(session),
        final_assistant_message,
        final_user_message,
        latest_message,
    }
    .render()
    .expect("session inspect template must render");
    Ok(ToolResult::text(text))
}

async fn execute_messages(
    db_path: PathBuf,
    request: SessionMessagesRequest,
) -> Result<ToolResult, SessionToolError> {
    let db = ChatDb::open(&db_path).await?;
    let session = db.get_session(&request.session_id).await?.ok_or_else(|| {
        SessionToolError::SessionNotFound {
            session_id: request.session_id.clone(),
        }
    })?;
    let messages = match request.around {
        None => db.get_messages(&request.session_id).await?,
        Some(window) => {
            let context = i64::try_from(window.context).unwrap_or(i64::MAX);
            db.messages_around(&request.session_id, window.message_id, context)
                .await?
                .ok_or_else(|| SessionToolError::MessageNotFound {
                    session_id: request.session_id.clone(),
                    message_id: window.message_id,
                })?
        }
    }
    .into_iter()
    .map(SessionMessageView::from)
    .collect::<Vec<_>>();

    let text = SessionMessagesText {
        session: SessionSummaryView::from(session),
        messages,
    }
    .render()
    .expect("session messages template must render");
    Ok(ToolResult::text(text))
}

async fn execute_list(
    db_path: PathBuf,
    request: SessionListRequest,
) -> Result<ToolResult, SessionToolError> {
    let db = ChatDb::open(&db_path).await?;
    let lowered_title = request.title_contains.as_deref().map(str::to_lowercase);
    let mut sessions = db
        .list_sessions()
        .await?
        .into_iter()
        .filter(|session| {
            if !request.include_current && session.id == request.current_session_id {
                return false;
            }
            if !request.include_archived && session.archived {
                return false;
            }
            if let Some(profile_id) = request.profile_id.as_deref()
                && session.profile_id.as_deref() != Some(profile_id)
            {
                return false;
            }
            if let Some(model) = request.model.as_deref()
                && session.model.as_deref() != Some(model)
            {
                return false;
            }
            if let Some(title_contains) = lowered_title.as_deref() {
                let title = session.title.as_deref().unwrap_or_default().to_lowercase();
                if !title.contains(title_contains) {
                    return false;
                }
            }
            if let Some(since) = request.since.as_deref()
                && session.updated_at.as_str() < since
            {
                return false;
            }
            if let Some(until) = request.until.as_deref()
                && session.updated_at.as_str() > until
            {
                return false;
            }
            true
        })
        .collect::<Vec<_>>();
    sessions.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
    let total_matches = sessions.len();
    let results = sessions
        .into_iter()
        .skip(request.offset)
        .take(request.limit)
        .map(SessionSummaryView::from)
        .collect::<Vec<_>>();

    let text = SessionListText {
        total_matches,
        results,
    }
    .render()
    .expect("session list template must render");
    Ok(ToolResult::text(text))
}

#[derive(Debug, Clone)]
struct SessionMatchRow {
    session_id: String,
    profile_id: String,
    title: String,
    model: String,
    archived: bool,
    role: String,
    content: String,
    preview: String,
    timestamp: String,
    updated_at: String,
    message_id: i64,
    message_count: i32,
    score: f64,
}

impl SessionMatchRow {
    fn from_indexed(row: IndexedMessageRow, score: f64) -> Self {
        Self {
            session_id: row.session_id,
            profile_id: row.profile_id.unwrap_or_default(),
            title: row.title.unwrap_or_default(),
            model: row.model.unwrap_or_default(),
            archived: row.archived,
            role: row.role,
            content: row.content,
            preview: row.preview.unwrap_or_default(),
            timestamp: row.timestamp.unwrap_or_default(),
            updated_at: row.updated_at,
            message_id: row.message_id,
            message_count: row.message_count,
            score,
        }
    }
}

#[derive(Debug, Clone)]
struct MessageResult {
    session_id: String,
    title: String,
    model: String,
    role: String,
    timestamp: String,
    message_id: i64,
    score: f64,
    snippet: String,
    content: Option<String>,
}

impl MessageResult {
    fn from_row(row: SessionMatchRow, include_content: bool) -> Self {
        let snippet = if row.content.is_empty() {
            truncate_text(&row.preview, 240)
        } else {
            truncate_text(&row.content, 240)
        };

        Self {
            session_id: row.session_id,
            title: row.title,
            model: row.model,
            role: row.role,
            timestamp: row.timestamp,
            message_id: row.message_id,
            score: (row.score * 100.0).round() / 100.0,
            snippet,
            content: include_content.then_some(row.content),
        }
    }
}

#[derive(Debug, Clone)]
struct SessionResult {
    session_id: String,
    title: String,
    model: String,
    updated_at: String,
    message_count: i32,
    match_count: usize,
    top_score: f64,
    highlights: Vec<MessageResult>,
}

fn row_matches_session_filters(row: &SessionMatchRow, args: &SessionSearchRequest) -> bool {
    if let Some(session_id) = &args.session_id
        && &row.session_id != session_id
    {
        return false;
    }
    if let Some(excluded) = &args.exclude_session_id
        && &row.session_id == excluded
    {
        return false;
    }
    if let Some(model) = &args.model
        && &row.model != model
    {
        return false;
    }
    if let Some(profile_id) = &args.profile_id
        && &row.profile_id != profile_id
    {
        return false;
    }
    if let Some(role) = &args.role
        && &row.role != role
    {
        return false;
    }
    if let Some(since) = &args.since
        && &row.timestamp < since
    {
        return false;
    }
    if let Some(until) = &args.until
        && &row.timestamp > until
    {
        return false;
    }
    if let Some(title_contains) = &args.title_contains
        && !row
            .title
            .to_lowercase()
            .contains(&title_contains.to_lowercase())
    {
        return false;
    }
    args.include_archived || !row.archived
}

pub(super) fn truncate_text(input: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in input.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn finalize_rows_with_total(
    rows: &[SessionMatchRow],
    total_matches: usize,
    args: &SessionSearchRequest,
) -> ToolResult {
    let start = args.offset.min(rows.len());
    let end = (start + args.limit).min(rows.len());
    let rows = rows[start..end].to_vec();

    let text = if args.output_mode == SessionOutputMode::Messages {
        let items: Vec<MessageResult> = rows
            .into_iter()
            .map(|row| MessageResult::from_row(row, args.include_content))
            .collect();
        SessionSearchMessagesText {
            query: args.query.clone(),
            total_matches,
            items,
        }
        .render()
        .expect("session search template must render")
    } else {
        let mut grouped: HashMap<String, SessionResult> = HashMap::new();
        for row in rows {
            let entry = grouped
                .entry(row.session_id.clone())
                .or_insert_with(|| SessionResult {
                    session_id: row.session_id.clone(),
                    title: row.title.clone(),
                    model: row.model.clone(),
                    updated_at: row.updated_at.clone(),
                    message_count: row.message_count,
                    match_count: 0,
                    top_score: row.score,
                    highlights: Vec::new(),
                });
            entry.match_count += 1;
            if row.score > entry.top_score {
                entry.top_score = row.score;
            }
            if entry.highlights.len() < 3 {
                entry
                    .highlights
                    .push(MessageResult::from_row(row, args.include_content));
            }
        }

        let mut items: Vec<SessionResult> = grouped.into_values().collect();
        items.sort_by(|a, b| {
            b.top_score
                .partial_cmp(&a.top_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });

        SessionSearchSessionsText {
            query: args.query.clone(),
            total_matches,
            items,
        }
        .render()
        .expect("session search template must render")
    };

    ToolResult::text(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{cli_to_json, schema_to_help_for};
    use tempfile::tempdir;

    fn parse_cli(argv: &[&str]) -> SessionArgs {
        let schema = serde_json::to_value(schemars::schema_for!(SessionArgs)).expect("schema");
        let words: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
        let value = cli_to_json(&schema, &words).unwrap_or_else(|e| panic!("{argv:?} failed: {e}"));
        serde_json::from_value(value).unwrap_or_else(|e| panic!("{argv:?} deserialise failed: {e}"))
    }

    fn defaults() -> SearchDefaults {
        SearchDefaults {
            current_session_id: "current".to_string(),
        }
    }

    #[test]
    fn cli_subcommands_parse_search_find_inspect_messages_and_list() {
        let search = parse_cli(&[
            "search",
            "decode meter UsageUpdate TokenEstimate 877",
            "--limit",
            "10",
            "--session-id",
            "ray-option",
        ]);
        let SessionExecutionPlan::Search(req) =
            build_execution_plan(search, &defaults()).expect("search plan")
        else {
            panic!("expected search plan");
        };
        assert_eq!(req.query, "decode meter UsageUpdate TokenEstimate 877");
        assert_eq!(req.limit, 10);
        assert_eq!(req.session_id.as_deref(), Some("ray-option"));

        // Unquoted multi-word search also joins cleanly.
        let multi = parse_cli(&["search", "decode", "meter", "877"]);
        let SessionExecutionPlan::Search(req) =
            build_execution_plan(multi, &defaults()).expect("multi-word search")
        else {
            panic!("expected search plan");
        };
        assert_eq!(req.query, "decode meter 877");

        let find_args = parse_cli(&[
            "find",
            "roll   out",
            "--session-id",
            "alpha",
            "--role",
            "user",
            "--since",
            "2026-01-01T00:00:00Z",
            "--until",
            "2026-02-01T00:00:00Z",
            "--title-contains",
            "deploy",
            "--ignore-case",
            "--context",
            "2",
            "--count",
            "--tools",
            "--limit",
            "5",
            "--offset",
            "7",
        ]);
        let SessionExecutionPlan::Find(request) =
            build_execution_plan(find_args, &defaults()).expect("find plan")
        else {
            panic!("expected find plan");
        };
        assert_eq!(request.pattern, "roll   out");
        assert_eq!(request.session.as_deref(), Some("alpha"));
        assert_eq!(request.role.as_deref(), Some("user"));
        assert_eq!(request.since.as_deref(), Some("2026-01-01T00:00:00Z"));
        assert_eq!(request.until.as_deref(), Some("2026-02-01T00:00:00Z"));
        assert_eq!(request.title.as_deref(), Some("deploy"));
        assert!(request.ignore_case && request.count && request.tools);
        assert_eq!(request.context, Some(2));
        assert_eq!((request.limit, request.offset), (5, 7));

        let inspect = parse_cli(&["inspect", "abc123"]);
        let SessionExecutionPlan::Inspect(req) =
            build_execution_plan(inspect, &defaults()).expect("inspect plan")
        else {
            panic!("expected inspect plan");
        };
        assert_eq!(req.session_id, "abc123");

        let messages = parse_cli(&["messages", "abc123", "--around", "42", "--context", "2"]);
        let SessionExecutionPlan::Messages(req) =
            build_execution_plan(messages, &defaults()).expect("messages plan")
        else {
            panic!("expected messages plan");
        };
        assert_eq!(req.session_id, "abc123");
        assert_eq!(req.around.map(|w| (w.message_id, w.context)), Some((42, 2)));

        let list = parse_cli(&["list", "--limit", "5", "--include-archived"]);
        let SessionExecutionPlan::List(req) =
            build_execution_plan(list, &defaults()).expect("list plan")
        else {
            panic!("expected list plan");
        };
        assert_eq!(req.limit, 5);
        assert!(req.include_archived);

        // Subcommand-level --help displays that subcommand's own flags.
        let schema = serde_json::to_value(schemars::schema_for!(SessionArgs)).expect("schema");
        let help = schema_to_help_for(&schema, &["find".into(), "--help".into()]);
        assert!(help.contains("--ignore-case"), "{help}");
        assert!(help.contains("<pattern>..."), "{help}");
    }

    #[test]
    fn find_without_a_pattern_is_refused() {
        let schema = serde_json::to_value(schemars::schema_for!(SessionArgs)).expect("schema");
        let err = cli_to_json(&schema, &["find".into()]).expect_err("find needs a pattern");
        assert!(err.to_string().contains("pattern"), "{err}");
    }

    #[tokio::test]
    async fn session_find_searches_history_through_the_session_tool_path() {
        use crate::db::MessageMeta;
        use crate::session::MessageRole;

        let temp = tempdir().expect("tempdir");
        let db_path = temp.path().join("history.db");
        let db = ChatDb::open(&db_path).await.expect("db should open");
        db.create_session("alpha", Some("Deploy plan"), Some("m"))
            .await
            .expect("session");
        db.append_message(
            "alpha",
            MessageRole::User,
            "roll out the canary",
            Some("2026-01-01T10:00:00Z"),
            MessageMeta::default(),
        )
        .await
        .expect("append");

        let args = parse_cli(&["find", "CANARY", "--ignore-case"]);
        let plan = build_execution_plan(args, &defaults()).expect("find plan");
        let text = execute_plan(db_path, None, "current".to_string(), plan)
            .await
            .expect("find runs without a search index")
            .as_text()
            .expect("text")
            .to_string();
        assert!(text.contains("Showing 1 matching message(s)"), "{text}");
        assert!(text.contains("> roll out the canary"), "{text}");
    }

    #[tokio::test]
    async fn messages_around_returns_exactly_the_window() {
        use crate::db::MessageMeta;
        use crate::session::MessageRole;

        let temp = tempdir().expect("tempdir");
        let db_path = temp.path().join("history.db");
        let db = ChatDb::open(&db_path).await.expect("db should open");
        db.create_session("s1", Some("t"), Some("m"))
            .await
            .expect("session");
        db.create_session("s2", Some("t"), Some("m"))
            .await
            .expect("session");
        let mut ids = Vec::new();
        for n in 0..9 {
            // An interleaved row of another session must not enter the window.
            let session = if n == 4 { "s2" } else { "s1" };
            let message = db
                .append_message(
                    session,
                    MessageRole::User,
                    &format!("body {n}"),
                    Some("2026-01-01T00:00:00Z"),
                    MessageMeta::default(),
                )
                .await
                .expect("append");
            ids.push(i64::from(message.id));
        }

        let SessionExecutionPlan::Messages(request) = build_execution_plan(
            parse_cli(&[
                "messages",
                "s1",
                "--around",
                &ids[6].to_string(),
                "--context",
                "2",
            ]),
            &defaults(),
        )
        .expect("messages plan") else {
            panic!("expected messages plan");
        };
        let text = execute_messages(db_path.clone(), request)
            .await
            .expect("messages")
            .as_text()
            .expect("text")
            .to_string();
        assert!(text.contains("5 message(s):"), "{text}");
        for n in [3, 5, 6, 7, 8] {
            assert!(
                text.contains(&format!("body {n}\n")) || text.ends_with(&format!("body {n}\n")),
                "{text}"
            );
        }
        for n in [0, 1, 2, 4] {
            assert!(!text.contains(&format!("body {n}")), "{text}");
        }

        let SessionExecutionPlan::Messages(missing_req) = build_execution_plan(
            parse_cli(&["messages", "s1", "--around", &ids[4].to_string()]),
            &defaults(),
        )
        .expect("messages plan") else {
            panic!("expected messages plan");
        };
        let missing = execute_messages(db_path, missing_req)
            .await
            .expect_err("message of another session");
        assert!(missing.to_string().contains("has no message"), "{missing}");
    }

    fn match_row(session_id: &str, message_id: i64, content: &str) -> SessionMatchRow {
        SessionMatchRow {
            session_id: session_id.to_string(),
            profile_id: "profile".to_string(),
            title: "title".to_string(),
            model: "model".to_string(),
            archived: false,
            role: "user".to_string(),
            content: content.to_string(),
            preview: String::new(),
            timestamp: String::new(),
            updated_at: String::new(),
            message_id,
            message_count: 1,
            score: 1.0,
        }
    }

    #[test]
    fn current_context_filter_removes_only_visible_current_session_hits() {
        let window = vec![aither_core::llm::Message::user(
            "Already visible current-session content",
        )];
        let rows = vec![
            match_row("current", 1, "Already visible current-session content"),
            match_row("current", 2, "Older content not in the window"),
            match_row("other", 3, "Already visible current-session content"),
        ];

        let filtered = filter_rows_against_messages("current", &window, rows);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].message_id, 2);
        assert_eq!(filtered[1].session_id, "other");
    }

    fn summary(session_id: &str, archived: bool) -> SessionSummaryView {
        SessionSummaryView {
            session_id: session_id.to_string(),
            title: "Plan".to_string(),
            model: "m1".to_string(),
            profile_id: Some("p1".to_string()),
            archived,
            created_at: "2026-01-01".to_string(),
            updated_at: "2026-01-02".to_string(),
            message_count: 4,
            preview: "first words".to_string(),
        }
    }

    fn message(message_id: i32, role: &str, content: &str) -> SessionMessageView {
        SessionMessageView {
            message_id,
            role: role.to_string(),
            timestamp: Some("2026-01-02T10:00:00Z".to_string()),
            content: content.to_string(),
        }
    }

    #[test]
    fn list_result_reads_as_sentences_and_session_lines() {
        let text = SessionListText {
            total_matches: 5,
            results: vec![summary("s1", false), summary("s2", true)],
        }
        .render()
        .expect("session list template must render");
        assert_eq!(
            text,
            "Showing 2 of 5 matching session(s).\n\nSession s1 \"Plan\" (model: m1, 4 messages, updated 2026-01-02, profile p1, created 2026-01-01)\nPreview: first words\n\nSession s2 \"Plan\" (model: m1, 4 messages, updated 2026-01-02, archived, profile p1, created 2026-01-01)\nPreview: first words\n"
        );
    }

    #[test]
    fn messages_result_lists_each_message_with_role_and_time() {
        let text = SessionMessagesText {
            session: summary("s1", false),
            messages: vec![message(1, "user", "hi"), message(2, "assistant", "hello")],
        }
        .render()
        .expect("session messages template must render");
        assert_eq!(
            text,
            "Session s1 \"Plan\" (model: m1, 4 messages, updated 2026-01-02, profile p1, created 2026-01-01)\nPreview: first words\n2 message(s):\n\nMessage 1 (user, 2026-01-02T10:00:00Z):\nhi\n\nMessage 2 (assistant, 2026-01-02T10:00:00Z):\nhello\n"
        );
    }

    #[test]
    fn inspect_result_names_the_final_messages() {
        let text = SessionInspectText {
            session: summary("s1", false),
            final_assistant_message: Some(message(2, "assistant", "done")),
            final_user_message: Some(message(1, "user", "go")),
            latest_message: None,
        }
        .render()
        .expect("session inspect template must render");
        assert_eq!(
            text,
            "Session s1 \"Plan\" (model: m1, 4 messages, updated 2026-01-02, profile p1, created 2026-01-01)\nPreview: first words\n\nFinal assistant message:\nMessage 2 (assistant, 2026-01-02T10:00:00Z):\ndone\n\nFinal user message:\nMessage 1 (user, 2026-01-02T10:00:00Z):\ngo\n"
        );
    }

    #[test]
    fn search_results_state_query_mode_and_matches() {
        let item = MessageResult::from_row(match_row("s1", 7, "needle in a haystack"), true);
        let text = SessionSearchMessagesText {
            query: "needle".to_string(),
            total_matches: 1,
            items: vec![item],
        }
        .render()
        .expect("session search template must render");
        assert!(
            text.starts_with(
                "Search \"needle\": showing 1 of 1 matching message(s).\n\nMessage 7 ("
            ),
            "unexpected search text: {text}"
        );
        assert!(text.contains("score 1."), "{text}");
        assert!(text.contains("Snippet: needle in a haystack"), "{text}");
        assert!(text.contains("Content:\nneedle in a haystack"), "{text}");
    }
}
