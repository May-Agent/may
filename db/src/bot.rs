//! SQLite persistence for May Bots: bots, durable monotonic `bot_inbox`,
//! user chat messages, internal trace entries, context snapshots with
//! `SeenMemoryLedger`, delegated workers + checkpoints + timestamped messages,
//! supervised sessions, approval triage rows, schedules, and `store_fact` queue.

use std::str::FromStr;

use may_protocol::bot::{
    BotApprovalGate, BotApprovalItem, BotApprovalPolicy, BotApprovalStatus, BotChatMessage,
    BotDelegateStatus, BotDelegateSummary, BotInboxEntry, BotInboxKind, BotScheduleItem,
    BotTraceEntry, SeenMemoryLedger, format_monotonic_utc, next_monotonic_ts_ms, parse_utc_to_ms,
};

use askama::Template;

use crate::common::{I32ValueRow, I64ValueRow, storage_error};
use crate::context_snapshot::CONTEXT_SNAPSHOT_FORMAT;
use crate::session_run::RunFence;
use crate::{ChatDb, ChatDbError, query, truncate_preview};

/// Persisted row for one May Bot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotRow {
    /// Primary bot identifier.
    pub id: String,
    /// Stable `word-word-word` `AgentDirectory` identifier.
    pub agent_id: String,
    /// Display name.
    pub name: String,
    /// Optional persona prompt.
    pub persona: Option<String>,
    /// Optional explicit model selector.
    pub model: Option<String>,
    /// Optional profile id.
    pub profile_id: Option<String>,
    /// Whether the bot's resident loop is enabled.
    pub enabled: bool,
    /// Live per-gate approval policy.
    pub approval_policy: BotApprovalPolicy,
    /// Last assigned monotonic UTC timestamp in Unix milliseconds.
    pub last_ts_ms: i64,
    /// Creation timestamp (UTC).
    pub created_at: String,
    /// Last update timestamp (UTC).
    pub updated_at: String,
}

/// Parameters for creating a new bot row.
#[derive(Debug, Clone)]
pub struct NewBotRow<'a> {
    /// Primary bot id.
    pub id: &'a str,
    /// Stable `word-word-word` `agent_id`.
    pub agent_id: &'a str,
    /// Display name.
    pub name: &'a str,
    /// Optional persona prompt.
    pub persona: Option<&'a str>,
    /// Optional model selector.
    pub model: Option<&'a str>,
    /// Optional profile id.
    pub profile_id: Option<&'a str>,
    /// Whether enabled.
    pub enabled: bool,
    /// Approval policy.
    pub approval_policy: &'a BotApprovalPolicy,
}

/// Parameters for updating an existing bot row.
#[derive(Debug, Clone, Default)]
pub struct UpdateBotRow<'a> {
    /// New name.
    pub name: Option<&'a str>,
    /// New persona (`Some(None)` clears).
    pub persona: Option<Option<&'a str>>,
    /// New model (`Some(None)` clears).
    pub model: Option<Option<&'a str>>,
    /// New enabled flag.
    pub enabled: Option<bool>,
    /// New approval policy.
    pub approval_policy: Option<&'a BotApprovalPolicy>,
}

/// Parameters for enqueueing an entry into `bot_inbox`.
#[derive(Debug, Clone)]
pub struct NewBotInboxEntry<'a> {
    /// Target bot id.
    pub bot_id: &'a str,
    /// Event kind.
    pub kind: BotInboxKind,
    /// Optional sender identifier.
    pub sender_id: Option<&'a str>,
    /// Optional sender display name.
    pub sender_name: Option<&'a str>,
    /// Event text payload.
    pub body: &'a str,
    /// Optional structured JSON metadata.
    pub meta_json: Option<&'a str>,
}

/// Terminal classification a supervised-session turn reports to its bot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotSessionReportOutcome {
    /// The turn finished its work.
    Completed,
    /// A provider or internal error ended it.
    Failed,
    /// The user or the turn's owning client stopped it.
    Cancelled,
}

impl BotSessionReportOutcome {
    /// Stable wire string for the `session_event` metadata.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Past-tense phrase the inbox body renders with.
    #[must_use]
    const fn verb(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "was cancelled",
        }
    }
}

/// One terminal report for a supervised session's turn, deduplicated across
/// retries and restarts by its `turn_key` marker row.
#[derive(Debug, Clone)]
pub struct BotSessionReport {
    /// Stable turn identity: `run:{run_id}` for a direct turn,
    /// `queue:{entry_id}` for a queued message.
    pub turn_key: String,
    /// How the turn ended.
    pub outcome: BotSessionReportOutcome,
    /// The queued entry the turn was claimed from, when any: the report is
    /// recorded only once the entry is settled (`committed` or `failed`), so
    /// an entry released back for retry reports nothing yet.
    pub pending_entry_id: Option<i64>,
    /// Reply preview or failure detail the notice carries, when any.
    pub detail: Option<String>,
}

impl BotSessionReport {
    /// The report `fence`'s turn writes: `run:{run_id}` for a direct turn,
    /// `queue:{entry_id}` for a queued message — stable across provider
    /// retries and identical whether the persister or the run-boundary
    /// fallback builds it.
    #[must_use]
    pub fn for_turn(
        fence: &RunFence,
        pending_entry_id: Option<i64>,
        outcome: BotSessionReportOutcome,
        detail: Option<String>,
    ) -> Self {
        Self {
            turn_key: pending_entry_id.map_or_else(
                || format!("run:{}", fence.run_id),
                |id| format!("queue:{id}"),
            ),
            outcome,
            pending_entry_id,
            detail,
        }
    }
}

/// `meta_json` of a `session_event` inbox entry.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct BotSessionEventMeta<'a> {
    session_id: &'a str,
    turn_key: &'a str,
    outcome: &'a str,
}

/// One-line `session_event` inbox body.
#[derive(Template)]
#[template(path = "bot_session_event.txt", escape = "none")]
struct BotSessionEventTemplate<'a> {
    session_id: &'a str,
    /// `"completed"`, `"failed"` or `"was cancelled"`.
    verb: &'a str,
    detail: Option<&'a str>,
}

/// Stored bot context snapshot paired with its `SeenMemoryLedger`.
#[derive(Debug, Clone)]
pub struct StoredBotContextSnapshot {
    /// Restorable `aither_agent::AgentCheckpoint`.
    pub checkpoint: aither_agent::AgentCheckpoint,
    /// Uncompacted-window deduplication ledger.
    pub seen_memory: SeenMemoryLedger,
    /// Last update timestamp (UTC).
    pub updated_at: String,
}

/// A bot's in-flight inbox batch: at most one row lives in
/// `bot_active_batches`, written by [`ChatDb::begin_bot_batch`] and cleared by
/// [`ChatDb::complete_bot_batch`] or [`ChatDb::terminalize_bot_batch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotActiveBatch {
    /// Last `bot_inbox` id the batch covers (rows `id <= batch_id`).
    pub batch_id: i64,
    /// Whether the batch carried a user message the bot has not answered.
    pub needs_reply: bool,
    /// Memory-recall context assembled for the batch, restored on recovery.
    pub recall: Option<String>,
    /// Watermark: how many `bot_operations` rows the persisted context
    /// checkpoint already reflects. Only calls beyond this watermark are
    /// replayed into recovery context.
    pub checkpointed_ops: i64,
}

/// One mutating tool call journaled inside a batch (`bot_operations`). A row
/// with `result_json = NULL` means the call's outcome is unknown after a
/// restart and must never be replayed silently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotOperation {
    /// Batch the call belongs to (`bot_active_batches.batch_id`).
    pub batch_id: i64,
    /// Journal call id (`may_{batch}_{seq}`).
    pub call_id: String,
    /// Tool name (e.g. `send_message`).
    pub name: String,
    /// Serialized call arguments.
    pub args_json: String,
    /// Serialized `ToolResult` once finished; `NULL` while unknown.
    pub result_json: Option<String>,
    /// UTC timestamp the call was registered.
    pub started_at: String,
}

/// The user-visible chat notice written when a batch terminalizes.
#[derive(Debug, Clone, Copy)]
pub struct BotBatchNotice<'a> {
    /// Notice body (role `bot`, no inbox link).
    pub content: &'a str,
    /// Monotonic UTC millisecond key.
    pub ts_ms: i64,
    /// Formatted UTC timestamp.
    pub ts_utc: &'a str,
}

/// One timestamped message recorded for a delegated worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotDelegateMessageRow {
    /// Row id.
    pub id: i64,
    /// Delegated worker `agent_id`.
    pub agent_id: String,
    /// Owning bot id.
    pub bot_id: String,
    /// Message role (`user`, `assistant`, `tool`, `system`).
    pub role: String,
    /// Message body.
    pub content: String,
    /// Monotonic UTC millisecond key.
    pub ts_ms: i64,
    /// Formatted UTC timestamp.
    pub ts_utc: String,
}

/// Stored `store_fact` queue row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotStoreFactRow {
    /// Queue row id.
    pub id: i64,
    /// Owning bot id.
    pub bot_id: String,
    /// Journal operation id this queue item carries (`may_{batch}_{seq}`);
    /// rows enqueued before the mapping table existed get `legacy_{id}`.
    pub operation_id: String,
    /// Natural-language fact, correction, or deletion instruction.
    pub fact: String,
    /// Originating message UTC timestamp.
    pub source_time: String,
    /// Optional source agent id (`None` means the bot itself).
    pub source_agent: Option<String>,
    /// Queue status (`pending`, `done`, `failed`).
    pub status: String,
    /// Resulting git commit SHA in `memory.git`.
    pub commit_sha: Option<String>,
    /// Error message when `status == "failed"`.
    pub error: Option<String>,
    /// Enqueue timestamp (UTC).
    pub created_at: String,
    /// Completion timestamp (UTC).
    pub finished_at: Option<String>,
}

/// Parameters for creating a delegated worker row.
#[derive(Debug, Clone)]
pub struct NewBotDelegate<'a> {
    /// Stable `word-word-word` `agent_id`.
    pub agent_id: &'a str,
    /// Owning bot id.
    pub bot_id: &'a str,
    /// Display name.
    pub name: &'a str,
    /// Subagent definition name.
    pub definition: &'a str,
    /// Working directory path.
    pub work_dir: &'a str,
    /// Requested additional worktree paths; each becomes a real writable
    /// grant only after the workspace approval gate approves it.
    pub granted_worktrees: &'a [String],
}

/// Parameters for creating a bot-routed approval request.
#[derive(Debug, Clone)]
pub struct NewBotApproval<'a> {
    /// Request identifier.
    pub request_id: &'a str,
    /// Owning bot id.
    pub bot_id: &'a str,
    /// `"delegate"` or `"session"`.
    pub requester_kind: &'a str,
    /// Delegated worker `agent_id` or supervised `session_id`.
    pub requester_id: &'a str,
    /// Permission gate hit.
    pub gate: BotApprovalGate,
    /// Script, host, path, or publication text.
    pub subject: &'a str,
    /// Optional reason from requester.
    pub reason: Option<&'a str>,
    /// Initial status (`PendingBot` or `Escalated`).
    pub status: BotApprovalStatus,
    /// Optional escalation note.
    pub decision_note: Option<&'a str>,
}

/// Parameters for creating a bot schedule.
#[derive(Debug, Clone)]
pub struct NewBotSchedule<'a> {
    /// Schedule identifier.
    pub id: &'a str,
    /// Owning bot id.
    pub bot_id: &'a str,
    /// Human-readable name.
    pub name: &'a str,
    /// `"once"` or `"cron"`.
    pub kind: &'a str,
    /// Cron expression (UTC) for `cron` schedules.
    pub cron_expression: Option<&'a str>,
    /// RFC 3339 UTC timestamp for `once` schedules.
    pub run_at: Option<&'a str>,
    /// Prompt text enqueued into `bot_inbox`.
    pub prompt: &'a str,
    /// Next fire timestamp (UTC).
    pub next_fire_at: Option<&'a str>,
}

#[derive(Debug, serde::Deserialize, skyzen::FromRow)]
struct RawBotRow {
    id: String,
    agent_id: String,
    name: String,
    persona: Option<String>,
    model: Option<String>,
    profile_id: Option<String>,
    enabled: bool,
    approval_policy_json: String,
    last_ts_ms: i64,
    created_at: String,
    updated_at: String,
}

impl TryFrom<RawBotRow> for BotRow {
    type Error = ChatDbError;

    fn try_from(row: RawBotRow) -> Result<Self, Self::Error> {
        let approval_policy = serde_json::from_str::<BotApprovalPolicy>(&row.approval_policy_json)
            .map_err(|error| storage_error(format!("invalid bot approval policy JSON: {error}")))?;
        Ok(Self {
            id: row.id,
            agent_id: row.agent_id,
            name: row.name,
            persona: row.persona,
            model: row.model,
            profile_id: row.profile_id,
            enabled: row.enabled,
            approval_policy,
            last_ts_ms: row.last_ts_ms,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(Debug, serde::Deserialize, skyzen::FromRow)]
struct RawBotInboxRow {
    id: i64,
    bot_id: String,
    ts_ms: i64,
    ts_utc: String,
    kind: String,
    sender_id: Option<String>,
    sender_name: Option<String>,
    body: String,
    meta_json: Option<String>,
    consumed_at: Option<String>,
}

impl TryFrom<RawBotInboxRow> for BotInboxEntry {
    type Error = ChatDbError;

    fn try_from(row: RawBotInboxRow) -> Result<Self, Self::Error> {
        let kind = BotInboxKind::from_str(&row.kind)
            .map_err(|error| storage_error(format!("invalid bot inbox kind: {error}")))?;
        Ok(Self {
            id: row.id,
            bot_id: row.bot_id,
            ts_ms: row.ts_ms,
            ts_utc: row.ts_utc,
            kind,
            sender_id: row.sender_id,
            sender_name: row.sender_name,
            body: row.body,
            meta_json: row.meta_json,
            consumed_at: row.consumed_at,
        })
    }
}

#[derive(Debug, serde::Deserialize, skyzen::FromRow)]
struct RawBotChatRow {
    id: i64,
    bot_id: String,
    role: String,
    content: String,
    ts_ms: i64,
    ts_utc: String,
}

impl From<RawBotChatRow> for BotChatMessage {
    fn from(row: RawBotChatRow) -> Self {
        Self {
            id: row.id,
            bot_id: row.bot_id,
            role: row.role,
            content: row.content,
            ts_ms: row.ts_ms,
            ts_utc: row.ts_utc,
        }
    }
}

#[derive(Debug, serde::Deserialize, skyzen::FromRow)]
struct RawBotTraceRow {
    id: i64,
    bot_id: String,
    kind: String,
    content: String,
    ts_utc: String,
}

impl From<RawBotTraceRow> for BotTraceEntry {
    fn from(row: RawBotTraceRow) -> Self {
        Self {
            id: row.id,
            bot_id: row.bot_id,
            kind: row.kind,
            content: row.content,
            ts_utc: row.ts_utc,
        }
    }
}

#[derive(Debug, serde::Deserialize, skyzen::FromRow)]
struct RawBotSnapshotRow {
    format_version: i64,
    checkpoint_blob: Vec<u8>,
    seen_memory_json: String,
    updated_at: String,
}

#[derive(Debug, serde::Deserialize, skyzen::FromRow)]
struct RawBotDelegateRow {
    agent_id: String,
    bot_id: String,
    name: String,
    definition: String,
    work_dir: String,
    granted_worktrees_json: String,
    status: String,
    active_command: Option<String>,
    elapsed_ms: i64,
    prompt_tokens: i64,
    completion_tokens: i64,
    last_output: Option<String>,
    created_at: String,
    updated_at: String,
}

impl TryFrom<RawBotDelegateRow> for BotDelegateSummary {
    type Error = ChatDbError;

    fn try_from(row: RawBotDelegateRow) -> Result<Self, Self::Error> {
        let status = BotDelegateStatus::from_str(&row.status)
            .map_err(|error| storage_error(format!("invalid bot delegate status: {error}")))?;
        let granted_worktrees =
            serde_json::from_str::<Vec<String>>(&row.granted_worktrees_json).unwrap_or_default();
        Ok(Self {
            agent_id: row.agent_id,
            bot_id: row.bot_id,
            name: row.name,
            definition: row.definition,
            work_dir: row.work_dir,
            granted_worktrees,
            status,
            active_command: row.active_command,
            elapsed_ms: row.elapsed_ms,
            prompt_tokens: row.prompt_tokens,
            completion_tokens: row.completion_tokens,
            last_output: row.last_output,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(Debug, serde::Deserialize, skyzen::FromRow)]
struct RawDelegateCheckpointRow {
    checkpoint_blob: Option<Vec<u8>>,
    checkpoint_format: Option<i64>,
}

#[derive(Debug, serde::Deserialize, skyzen::FromRow)]
struct RawBotDelegateMessageRow {
    id: i64,
    agent_id: String,
    bot_id: String,
    role: String,
    content: String,
    ts_ms: i64,
    ts_utc: String,
}

impl From<RawBotDelegateMessageRow> for BotDelegateMessageRow {
    fn from(row: RawBotDelegateMessageRow) -> Self {
        Self {
            id: row.id,
            agent_id: row.agent_id,
            bot_id: row.bot_id,
            role: row.role,
            content: row.content,
            ts_ms: row.ts_ms,
            ts_utc: row.ts_utc,
        }
    }
}

#[derive(Debug, serde::Deserialize, skyzen::FromRow)]
struct RawBotApprovalRow {
    request_id: String,
    bot_id: String,
    requester_kind: String,
    requester_id: String,
    gate: String,
    subject: String,
    reason: Option<String>,
    status: String,
    decision_note: Option<String>,
    created_at: String,
    resolved_at: Option<String>,
}

impl TryFrom<RawBotApprovalRow> for BotApprovalItem {
    type Error = ChatDbError;

    fn try_from(row: RawBotApprovalRow) -> Result<Self, Self::Error> {
        let gate = BotApprovalGate::from_str(&row.gate)
            .map_err(|error| storage_error(format!("invalid bot approval gate: {error}")))?;
        let status = BotApprovalStatus::from_str(&row.status)
            .map_err(|error| storage_error(format!("invalid bot approval status: {error}")))?;
        Ok(Self {
            request_id: row.request_id,
            bot_id: row.bot_id,
            requester_kind: row.requester_kind,
            requester_id: row.requester_id,
            gate,
            subject: row.subject,
            reason: row.reason,
            status,
            decision_note: row.decision_note,
            created_at: row.created_at,
            resolved_at: row.resolved_at,
        })
    }
}

#[derive(Debug, serde::Deserialize, skyzen::FromRow)]
struct RawBotScheduleRow {
    id: String,
    bot_id: String,
    name: String,
    kind: String,
    cron_expression: Option<String>,
    run_at: Option<String>,
    prompt: String,
    enabled: bool,
    next_fire_at: Option<String>,
    last_fired_at: Option<String>,
}

impl From<RawBotScheduleRow> for BotScheduleItem {
    fn from(row: RawBotScheduleRow) -> Self {
        Self {
            id: row.id,
            bot_id: row.bot_id,
            name: row.name,
            kind: row.kind,
            cron_expression: row.cron_expression,
            run_at: row.run_at,
            prompt: row.prompt,
            enabled: row.enabled,
            next_fire_at: row.next_fire_at,
            last_fired_at: row.last_fired_at,
        }
    }
}

#[derive(Debug, serde::Deserialize, skyzen::FromRow)]
struct RawStoreFactRow {
    id: i64,
    bot_id: String,
    operation_id: Option<String>,
    fact: String,
    source_time: String,
    source_agent: Option<String>,
    status: String,
    commit_sha: Option<String>,
    error: Option<String>,
    created_at: String,
    finished_at: Option<String>,
}

#[derive(Debug, serde::Deserialize, skyzen::FromRow)]
struct RawBotActiveBatchRow {
    batch_id: i64,
    needs_reply: bool,
    recall: Option<String>,
    checkpointed_ops: i64,
}

#[derive(Debug, serde::Deserialize, skyzen::FromRow)]
struct RawBotOperationRow {
    batch_id: i64,
    call_id: String,
    name: String,
    args_json: String,
    result_json: Option<String>,
    started_at: String,
}

#[derive(Debug, serde::Deserialize, skyzen::FromRow)]
struct PathHashRow {
    path: String,
    hash: Option<String>,
}

impl From<RawStoreFactRow> for BotStoreFactRow {
    fn from(row: RawStoreFactRow) -> Self {
        Self {
            id: row.id,
            bot_id: row.bot_id,
            operation_id: row
                .operation_id
                .unwrap_or_else(|| format!("legacy_{}", row.id)),
            fact: row.fact,
            source_time: row.source_time,
            source_agent: row.source_agent,
            status: row.status,
            commit_sha: row.commit_sha,
            error: row.error,
            created_at: row.created_at,
            finished_at: row.finished_at,
        }
    }
}

#[derive(Debug, serde::Deserialize, skyzen::FromRow)]
struct StringValueRow {
    value: String,
}

impl ChatDb {
    // ── Bot CRUD ────────────────────────────────────────────────

    /// Inserts a new May Bot row.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage or serialization failure.
    pub async fn create_bot(&self, params: NewBotRow<'_>) -> Result<BotRow, ChatDbError> {
        let now = jiff::Timestamp::now().to_string();
        let policy_json = serde_json::to_string(params.approval_policy)
            .map_err(|error| storage_error(format!("failed to encode approval policy: {error}")))?;
        query!(
            self.db,
            "INSERT INTO bots (id, agent_id, name, persona, model, profile_id, enabled, approval_policy_json, last_ts_ms, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?)",
            params.id,
            params.agent_id,
            params.name,
            params.persona,
            params.model,
            params.profile_id,
            params.enabled,
            policy_json.as_str(),
            now.as_str(),
            now.as_str()
        )
        .execute()
        .await?;
        self.get_bot(params.id)
            .await?
            .ok_or_else(|| storage_error("inserted bot row not found"))
    }

    /// Lists all May Bots ordered by creation time ascending.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn list_bots(&self) -> Result<Vec<BotRow>, ChatDbError> {
        let rows = query!(
            self.db,
            "SELECT id, agent_id, name, persona, model, profile_id, enabled, approval_policy_json, last_ts_ms, created_at, updated_at FROM bots ORDER BY created_at ASC, id ASC"
        )
        .fetch_all::<RawBotRow>()
        .await?;
        rows.into_iter().map(BotRow::try_from).collect()
    }

    /// Looks up a bot by its primary `id`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn get_bot(&self, bot_id: &str) -> Result<Option<BotRow>, ChatDbError> {
        let row = query!(
            self.db,
            "SELECT id, agent_id, name, persona, model, profile_id, enabled, approval_policy_json, last_ts_ms, created_at, updated_at FROM bots WHERE id = ?",
            bot_id
        )
        .fetch_optional::<RawBotRow>()
        .await?;
        row.map(BotRow::try_from).transpose()
    }

    /// Looks up a bot by `id`, stable `agent_id`, or exact `name`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn find_bot_by_identifier(
        &self,
        identifier: &str,
    ) -> Result<Option<BotRow>, ChatDbError> {
        let row = query!(
            self.db,
            "SELECT id, agent_id, name, persona, model, profile_id, enabled, approval_policy_json, last_ts_ms, created_at, updated_at FROM bots WHERE id = ? OR agent_id = ? OR name = ? LIMIT 1",
            identifier,
            identifier,
            identifier
        )
        .fetch_optional::<RawBotRow>()
        .await?;
        row.map(BotRow::try_from).transpose()
    }

    /// Updates a bot's configuration in place (live-applied without restart).
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn update_bot(
        &self,
        bot_id: &str,
        patch: UpdateBotRow<'_>,
    ) -> Result<Option<BotRow>, ChatDbError> {
        let Some(existing) = self.get_bot(bot_id).await? else {
            return Ok(None);
        };
        let name = patch.name.unwrap_or(&existing.name);
        let persona = match patch.persona {
            Some(p) => p,
            None => existing.persona.as_deref(),
        };
        let model = match patch.model {
            Some(m) => m,
            None => existing.model.as_deref(),
        };
        let enabled = patch.enabled.unwrap_or(existing.enabled);
        let policy = patch.approval_policy.unwrap_or(&existing.approval_policy);
        let policy_json = serde_json::to_string(policy)
            .map_err(|error| storage_error(format!("failed to encode approval policy: {error}")))?;
        let now = jiff::Timestamp::now().to_string();
        query!(
            self.db,
            "UPDATE bots SET name = ?, persona = ?, model = ?, enabled = ?, approval_policy_json = ?, updated_at = ? WHERE id = ?",
            name,
            persona,
            model,
            enabled,
            policy_json.as_str(),
            now.as_str(),
            bot_id
        )
        .execute()
        .await?;
        self.get_bot(bot_id).await
    }

    /// Deletes a bot and all of its satellite rows in one transaction.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn delete_bot(&self, bot_id: &str) -> Result<bool, ChatDbError> {
        let existed = self.get_bot(bot_id).await?.is_some();
        if !existed {
            return Ok(false);
        }
        let mut tx = self.db.begin().await?;
        for sql in [
            "DELETE FROM bot_inbox WHERE bot_id = ?",
            "DELETE FROM bot_chat_messages WHERE bot_id = ?",
            "DELETE FROM bot_trace_entries WHERE bot_id = ?",
            "DELETE FROM bot_context_snapshots WHERE bot_id = ?",
            "DELETE FROM bot_delegate_messages WHERE bot_id = ?",
            "DELETE FROM bot_delegates WHERE bot_id = ?",
            "DELETE FROM bot_supervised_sessions WHERE bot_id = ?",
            "DELETE FROM bot_session_reports WHERE bot_id = ?",
            "DELETE FROM bot_approvals WHERE bot_id = ?",
            "DELETE FROM bot_schedules WHERE bot_id = ?",
            "DELETE FROM bot_store_fact_queue WHERE bot_id = ?",
            "DELETE FROM bot_fact_operations WHERE bot_id = ?",
            "DELETE FROM bot_memory_index WHERE bot_id = ?",
            "DELETE FROM bot_active_batches WHERE bot_id = ?",
            "DELETE FROM bot_operations WHERE bot_id = ?",
            "DELETE FROM bots WHERE id = ?",
        ] {
            query!(tx, sql, bot_id).execute().await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    // ── Monotonic Bot Inbox ─────────────────────────────────────

    /// Enqueues an entry into `bot_inbox` with a strictly monotonic per-bot
    /// UTC key (`UNIQUE(bot_id, ts_ms)`) derived from `now`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] when the bot does not exist or storage fails.
    pub async fn enqueue_bot_inbox_at(
        &self,
        entry: NewBotInboxEntry<'_>,
        now: jiff::Timestamp,
    ) -> Result<BotInboxEntry, ChatDbError> {
        let mut tx = self.db.begin().await?;
        let row = self.enqueue_bot_inbox_in_tx(&mut tx, entry, now).await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Enqueues an entry into `bot_inbox` inside `tx`, sharing its monotonic
    /// timestamp allocation so a report and its notice commit or roll back
    /// together.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] when the bot does not exist or storage fails.
    async fn enqueue_bot_inbox_in_tx(
        &self,
        tx: &mut skyzen_services::DbTransaction,
        entry: NewBotInboxEntry<'_>,
        now: jiff::Timestamp,
    ) -> Result<BotInboxEntry, ChatDbError> {
        let Some(last) = query!(
            tx,
            "SELECT last_ts_ms AS value FROM bots WHERE id = ?",
            entry.bot_id
        )
        .fetch_optional::<I64ValueRow>()
        .await?
        else {
            return Err(storage_error(format!("bot \"{}\" not found", entry.bot_id)));
        };
        let ts_ms = next_monotonic_ts_ms(now, last.value);
        let ts_utc = format_monotonic_utc(ts_ms);
        query!(
            tx,
            "UPDATE bots SET last_ts_ms = ? WHERE id = ?",
            ts_ms,
            entry.bot_id
        )
        .execute()
        .await?;
        query!(
            tx,
            "INSERT INTO bot_inbox (bot_id, ts_ms, ts_utc, kind, sender_id, sender_name, body, meta_json, consumed_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL)",
            entry.bot_id,
            ts_ms,
            ts_utc.as_str(),
            entry.kind.as_str(),
            entry.sender_id,
            entry.sender_name,
            entry.body,
            entry.meta_json
        )
        .execute()
        .await?;
        let row = query!(
            tx,
            "SELECT id, bot_id, ts_ms, ts_utc, kind, sender_id, sender_name, body, meta_json, consumed_at FROM bot_inbox WHERE bot_id = ? AND ts_ms = ?",
            entry.bot_id,
            ts_ms
        )
        .fetch_one::<RawBotInboxRow>()
        .await?;
        BotInboxEntry::try_from(row)
    }

    /// Enqueues an entry into `bot_inbox` stamped with the current wall clock.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn enqueue_bot_inbox(
        &self,
        entry: NewBotInboxEntry<'_>,
    ) -> Result<BotInboxEntry, ChatDbError> {
        self.enqueue_bot_inbox_at(entry, jiff::Timestamp::now())
            .await
    }

    /// Records `report` for `session_id` inside `tx` and, exactly once per
    /// `turn_key`, enqueues the owning bot's `session_event` inbox entry in
    /// the same transaction.
    ///
    /// Returns the owning bot to wake, only when this call inserted the
    /// marker: an unsupervised session, a duplicate turn key or a queued
    /// entry still pending produces no notice at all.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub(crate) async fn report_supervised_turn_in_tx(
        &self,
        tx: &mut skyzen_services::DbTransaction,
        session_id: &str,
        report: &BotSessionReport,
    ) -> Result<Option<String>, ChatDbError> {
        // A queued entry released back for a retry is not terminal yet.
        if let Some(entry_id) = report.pending_entry_id {
            let settled = query!(
                tx,
                "SELECT 1 AS value FROM session_pending_message_entries WHERE id = ? AND session_id = ? AND state IN ('committed', 'failed')",
                entry_id,
                session_id
            )
            .fetch_optional::<I32ValueRow>()
            .await?
            .is_some();
            if !settled {
                return Ok(None);
            }
        }
        let Some(owner) = query!(
            tx,
            "INSERT INTO bot_session_reports (session_id, turn_key, bot_id) SELECT session_id, ?, bot_id FROM bot_supervised_sessions WHERE session_id = ? ON CONFLICT(session_id, turn_key) DO NOTHING RETURNING bot_id AS value",
            report.turn_key.as_str(),
            session_id
        )
        .fetch_optional::<super::bot::StringValueRow>()
        .await?
        else {
            return Ok(None);
        };
        let bot_id = owner.value;
        let detail = report
            .detail
            .as_deref()
            .map(truncate_preview)
            .filter(|text| !text.is_empty());
        let body = BotSessionEventTemplate {
            session_id,
            verb: report.outcome.verb(),
            detail: detail.as_deref(),
        }
        .render()
        .map_err(|error| storage_error(format!("failed to render session event: {error}")))?;
        let meta = serde_json::to_string(&BotSessionEventMeta {
            session_id,
            turn_key: report.turn_key.as_str(),
            outcome: report.outcome.as_str(),
        })
        .map_err(|error| {
            storage_error(format!("failed to serialize session event meta: {error}"))
        })?;
        self.enqueue_bot_inbox_in_tx(
            tx,
            NewBotInboxEntry {
                bot_id: &bot_id,
                kind: BotInboxKind::SessionEvent,
                sender_id: Some(session_id),
                sender_name: None,
                body: &body,
                meta_json: Some(meta.as_str()),
            },
            jiff::Timestamp::now(),
        )
        .await?;
        Ok(Some(bot_id))
    }

    /// Records `report` under `fence`'s run and returns the owning bot to
    /// wake after commit.
    ///
    /// # Errors
    /// Returns [`ChatDbError::RunLost`] when `fence` no longer names the
    /// session's run, or [`ChatDbError`] on storage failure.
    pub async fn report_supervised_turn_as_run(
        &self,
        fence: &RunFence,
        report: &BotSessionReport,
    ) -> Result<Option<String>, ChatDbError> {
        let mut tx = self.begin_fenced(fence).await?;
        let bot_id = self
            .report_supervised_turn_in_tx(&mut tx, &fence.session_id, report)
            .await?;
        tx.commit().await?;
        Ok(bot_id)
    }

    /// Lists all unconsumed `bot_inbox` rows for `bot_id` in strictly
    /// monotonic `ts_ms` order WITHOUT marking them consumed; consumption
    /// happens inside [`ChatDb::begin_bot_batch`].
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn pending_bot_inbox(&self, bot_id: &str) -> Result<Vec<BotInboxEntry>, ChatDbError> {
        let rows = query!(
            self.db,
            "SELECT id, bot_id, ts_ms, ts_utc, kind, sender_id, sender_name, body, meta_json, consumed_at FROM bot_inbox WHERE bot_id = ? AND consumed_at IS NULL ORDER BY ts_ms ASC",
            bot_id
        )
        .fetch_all::<RawBotInboxRow>()
        .await?;
        rows.into_iter().map(BotInboxEntry::try_from).collect()
    }

    /// Encodes the agent checkpoint + seen-memory ledger and upserts
    /// `bot_context_snapshots` inside an open transaction.
    async fn save_bot_snapshot_tx(
        tx: &mut skyzen_services::DbTransaction,
        bot_id: &str,
        checkpoint: &aither_agent::AgentCheckpoint,
        seen_memory: &SeenMemoryLedger,
    ) -> Result<(), ChatDbError> {
        let blob = rmp_serde::to_vec_named(checkpoint)
            .map_err(|error| storage_error(format!("failed to encode bot checkpoint: {error}")))?;
        let seen_json = serde_json::to_string(seen_memory).map_err(|error| {
            storage_error(format!("failed to encode seen memory ledger: {error}"))
        })?;
        query!(
        tx,
        "INSERT INTO bot_context_snapshots (bot_id, format_version, checkpoint_blob, seen_memory_json, updated_at) VALUES (?, ?, ?, ?, ?) ON CONFLICT(bot_id) DO UPDATE SET format_version = excluded.format_version, checkpoint_blob = excluded.checkpoint_blob, seen_memory_json = excluded.seen_memory_json, updated_at = excluded.updated_at",
        bot_id,
        CONTEXT_SNAPSHOT_FORMAT,
        blob.as_slice(),
        seen_json.as_str(),
        jiff::Timestamp::now().to_string().as_str()
    )
    .execute()
    .await?;
        Ok(())
    }

    /// Atomically begins an inbox batch in one transaction: persists the
    /// context snapshot (which already carries the pushed batch message) and
    /// the seen-memory ledger, registers `batch` as the bot's active batch,
    /// and marks consumed only rows `id <= batch.batch_id`. Entries arriving
    /// later keep waiting for the next batch.
    ///
    /// `expected` is the number of unconsumed rows the caller read with
    /// [`ChatDb::pending_bot_inbox`]; the transaction rolls back when a
    /// different count is affected, so a stale caller never silently
    /// re-consumes.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on encoding or storage failure, or when the
    /// consumed-row count differs from `expected`.
    pub async fn begin_bot_batch(
        &self,
        bot_id: &str,
        batch: &BotActiveBatch,
        checkpoint: &aither_agent::AgentCheckpoint,
        seen_memory: &SeenMemoryLedger,
        expected: usize,
    ) -> Result<(), ChatDbError> {
        let mut tx = self.db.begin().await?;
        Self::save_bot_snapshot_tx(&mut tx, bot_id, checkpoint, seen_memory).await?;
        query!(
            tx,
            "INSERT INTO bot_active_batches (bot_id, batch_id, needs_reply, recall) VALUES (?, ?, ?, ?)",
            bot_id,
            batch.batch_id,
            batch.needs_reply,
            batch.recall.as_deref()
        )
        .execute()
        .await?;
        let affected = query!(
            tx,
            "UPDATE bot_inbox SET consumed_at = ? WHERE bot_id = ? AND consumed_at IS NULL AND id <= ?",
            jiff::Timestamp::now().to_string().as_str(),
            bot_id,
            batch.batch_id
        )
        .execute()
        .await?
        .rows_written;
        if usize::try_from(affected).unwrap_or(0) != expected {
            return Err(storage_error(format!(
                "begin batch for bot {bot_id} consumed {affected} inbox rows, expected {expected}"
            )));
        }
        tx.commit().await?;
        Ok(())
    }

    /// Atomically finishes an active batch in one transaction: persists the
    /// final context snapshot and seen-memory ledger, then removes the active
    /// row only when `batch_id` still matches — a stale or missing row rolls
    /// everything back.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on encoding or storage failure, or when no
    /// matching active row exists.
    pub async fn complete_bot_batch(
        &self,
        bot_id: &str,
        batch_id: i64,
        checkpoint: &aither_agent::AgentCheckpoint,
        seen_memory: &SeenMemoryLedger,
    ) -> Result<(), ChatDbError> {
        let mut tx = self.db.begin().await?;
        Self::save_bot_snapshot_tx(&mut tx, bot_id, checkpoint, seen_memory).await?;
        let affected = query!(
            tx,
            "DELETE FROM bot_active_batches WHERE bot_id = ? AND batch_id = ?",
            bot_id,
            batch_id
        )
        .execute()
        .await?
        .rows_written;
        if affected != 1 {
            return Err(storage_error(format!(
                "completing batch {batch_id} for bot {bot_id} matched {affected} active rows"
            )));
        }
        tx.commit().await?;
        Ok(())
    }

    /// Atomically terminalizes an active batch after an interrupted run with
    /// unknown tool effects in one transaction: persists the context snapshot
    /// extended with the recovery notice (so a later background wake never
    /// re-prompts the interrupted work), appends the user's uncertainty
    /// notice as a chat message and removes the active row only when
    /// `batch_id` matches. The unfinished `bot_operations` rows stay (result
    /// `NULL` = uncertain), so a restart never emits the notice twice.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on encoding or storage failure, or when no
    /// matching active row exists.
    pub async fn terminalize_bot_batch(
        &self,
        bot_id: &str,
        batch_id: i64,
        checkpoint: &aither_agent::AgentCheckpoint,
        seen_memory: &SeenMemoryLedger,
        notice: BotBatchNotice<'_>,
    ) -> Result<BotChatMessage, ChatDbError> {
        let mut tx = self.db.begin().await?;
        Self::save_bot_snapshot_tx(&mut tx, bot_id, checkpoint, seen_memory).await?;
        query!(
            tx,
            "INSERT INTO bot_chat_messages (bot_id, role, content, ts_ms, ts_utc, inbox_id) VALUES (?, ?, ?, ?, ?, ?)",
            bot_id,
            "bot",
            notice.content,
            notice.ts_ms,
            notice.ts_utc,
            Option::<i64>::None
        )
        .execute()
        .await?;
        let affected = query!(
            tx,
            "DELETE FROM bot_active_batches WHERE bot_id = ? AND batch_id = ?",
            bot_id,
            batch_id
        )
        .execute()
        .await?
        .rows_written;
        if affected != 1 {
            return Err(storage_error(format!(
                "terminalizing batch {batch_id} for bot {bot_id} matched {affected} active rows"
            )));
        }
        let row = query!(
            tx,
            "SELECT id, bot_id, role, content, ts_ms, ts_utc FROM bot_chat_messages WHERE bot_id = ? ORDER BY id DESC LIMIT 1",
            bot_id
        )
        .fetch_one::<RawBotChatRow>()
        .await?;
        tx.commit().await?;
        Ok(BotChatMessage::from(row))
    }

    /// Loads the bot's in-flight batch, if any.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn active_bot_batch(
        &self,
        bot_id: &str,
    ) -> Result<Option<BotActiveBatch>, ChatDbError> {
        let row = query!(
            self.db,
            "SELECT batch_id, needs_reply, recall, checkpointed_ops FROM bot_active_batches WHERE bot_id = ?",
            bot_id
        )
        .fetch_optional::<RawBotActiveBatchRow>()
        .await?;
        Ok(row.map(|row| BotActiveBatch {
            batch_id: row.batch_id,
            needs_reply: row.needs_reply,
            recall: row.recall,
            checkpointed_ops: row.checkpointed_ops,
        }))
    }

    /// Lists the journaled operations of a batch in dispatch order.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn bot_operations(
        &self,
        bot_id: &str,
        batch_id: i64,
    ) -> Result<Vec<BotOperation>, ChatDbError> {
        let rows = query!(
            self.db,
            "SELECT batch_id, call_id, name, args_json, result_json, started_at FROM bot_operations WHERE bot_id = ? AND batch_id = ? ORDER BY rowid",
            bot_id,
            batch_id
        )
        .fetch_all::<RawBotOperationRow>()
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| BotOperation {
                batch_id: row.batch_id,
                call_id: row.call_id,
                name: row.name,
                args_json: row.args_json,
                result_json: row.result_json,
                started_at: row.started_at,
            })
            .collect())
    }

    /// Journals the start of a mutating tool call inside the active batch.
    /// The insert only lands when `bot_active_batches` still holds
    /// `(bot_id, batch_id)`, so a call can never be journaled into a batch
    /// that already completed or terminalized.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure, or when the active batch
    /// no longer matches.
    pub async fn begin_bot_operation(
        &self,
        bot_id: &str,
        batch_id: i64,
        call_id: &str,
        name: &str,
        args_json: &str,
    ) -> Result<(), ChatDbError> {
        let affected = query!(
            self.db,
            "INSERT INTO bot_operations (bot_id, batch_id, call_id, name, args_json, started_at) SELECT ?, ?, ?, ?, ?, ? WHERE EXISTS (SELECT 1 FROM bot_active_batches WHERE bot_id = ? AND batch_id = ?)",
            bot_id,
            batch_id,
            call_id,
            name,
            args_json,
            jiff::Timestamp::now().to_string().as_str(),
            bot_id,
            batch_id
        )
        .execute()
        .await?
        .rows_written;
        if affected != 1 {
            return Err(storage_error(format!(
                "operation {call_id} ({name}) for bot {bot_id} is not inside active batch {batch_id}"
            )));
        }
        Ok(())
    }

    /// Journals the outcome of a mutating tool call once: the update only
    /// lands on the row still carrying `result_json IS NULL` while the batch
    /// remains active, so a denied or replayed call can never overwrite a
    /// recorded result.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure, or when no such open
    /// operation exists in the active batch.
    pub async fn finish_bot_operation(
        &self,
        bot_id: &str,
        batch_id: i64,
        call_id: &str,
        result_json: &str,
    ) -> Result<(), ChatDbError> {
        let affected = query!(
            self.db,
            "UPDATE bot_operations SET result_json = ? WHERE bot_id = ? AND batch_id = ? AND call_id = ? AND result_json IS NULL AND EXISTS (SELECT 1 FROM bot_active_batches WHERE bot_id = ? AND batch_id = ?)",
            result_json,
            bot_id,
            batch_id,
            call_id,
            bot_id,
            batch_id
        )
        .execute()
        .await?
        .rows_written;
        if affected != 1 {
            return Err(storage_error(format!(
                "no open operation {call_id} in active batch {batch_id} for bot {bot_id}"
            )));
        }
        Ok(())
    }

    /// Counts unconsumed `bot_inbox` entries for `bot_id`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn count_unconsumed_bot_inbox(&self, bot_id: &str) -> Result<usize, ChatDbError> {
        let row = query!(
            self.db,
            "SELECT COUNT(*) AS value FROM bot_inbox WHERE bot_id = ? AND consumed_at IS NULL",
            bot_id
        )
        .fetch_one::<I64ValueRow>()
        .await?;
        Ok(usize::try_from(row.value).unwrap_or(0))
    }

    /// Highest `bot_inbox` id ever enqueued for `bot_id` (0 when none) — the
    /// high-water a drive attempt uses to tell genuinely newer input apart
    /// from a belated wake token for already-seen work.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn latest_bot_inbox_id(&self, bot_id: &str) -> Result<i64, ChatDbError> {
        let row = query!(
            self.db,
            "SELECT COALESCE(MAX(id), 0) AS value FROM bot_inbox WHERE bot_id = ?",
            bot_id
        )
        .fetch_one::<I64ValueRow>()
        .await?;
        Ok(row.value)
    }

    /// Lists recent `bot_inbox` entries for inspection.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn list_bot_inbox(
        &self,
        bot_id: &str,
        limit: i64,
    ) -> Result<Vec<BotInboxEntry>, ChatDbError> {
        let rows = query!(
            self.db,
            "SELECT id, bot_id, ts_ms, ts_utc, kind, sender_id, sender_name, body, meta_json, consumed_at FROM bot_inbox WHERE bot_id = ? ORDER BY ts_ms DESC LIMIT ?",
            bot_id,
            limit
        )
        .fetch_all::<RawBotInboxRow>()
        .await?;
        let mut items: Vec<BotInboxEntry> = rows
            .into_iter()
            .map(BotInboxEntry::try_from)
            .collect::<Result<_, _>>()?;
        items.reverse();
        Ok(items)
    }

    /// Resolves a `bot_inbox` entry by `(bot_id, source_time)` (matching either
    /// exact `ts_utc` or parsed `ts_ms`) for `store_fact` verbatim quote resolution.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn find_bot_inbox_by_time(
        &self,
        bot_id: &str,
        source_time: &str,
    ) -> Result<Option<BotInboxEntry>, ChatDbError> {
        if let Some(row) = query!(
            self.db,
            "SELECT id, bot_id, ts_ms, ts_utc, kind, sender_id, sender_name, body, meta_json, consumed_at FROM bot_inbox WHERE bot_id = ? AND ts_utc = ?",
            bot_id,
            source_time
        )
        .fetch_optional::<RawBotInboxRow>()
        .await?
        {
            return Ok(Some(BotInboxEntry::try_from(row)?));
        }
        if let Ok(ts_ms) = parse_utc_to_ms(source_time)
            && let Some(row) = query!(
                self.db,
                "SELECT id, bot_id, ts_ms, ts_utc, kind, sender_id, sender_name, body, meta_json, consumed_at FROM bot_inbox WHERE bot_id = ? AND ts_ms = ?",
                bot_id,
                ts_ms
            )
            .fetch_optional::<RawBotInboxRow>()
            .await?
        {
            return Ok(Some(BotInboxEntry::try_from(row)?));
        }
        Ok(None)
    }

    // ── User Chat Messages & Internal Run Trace ─────────────────

    /// Appends a user-visible chat message (`role` = `"user"` or `"bot"`).
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn append_bot_chat_message(
        &self,
        bot_id: &str,
        role: &str,
        content: &str,
        ts_ms: i64,
        ts_utc: &str,
        inbox_id: Option<i64>,
    ) -> Result<BotChatMessage, ChatDbError> {
        query!(
            self.db,
            "INSERT INTO bot_chat_messages (bot_id, role, content, ts_ms, ts_utc, inbox_id) VALUES (?, ?, ?, ?, ?, ?)",
            bot_id,
            role,
            content,
            ts_ms,
            ts_utc,
            inbox_id
        )
        .execute()
        .await?;
        let row = query!(
            self.db,
            "SELECT id, bot_id, role, content, ts_ms, ts_utc FROM bot_chat_messages WHERE bot_id = ? ORDER BY id DESC LIMIT 1",
            bot_id
        )
        .fetch_one::<RawBotChatRow>()
        .await?;
        Ok(BotChatMessage::from(row))
    }

    /// Lists user <-> bot chat messages in chronological order.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn list_bot_chat_messages(
        &self,
        bot_id: &str,
        limit: i64,
    ) -> Result<Vec<BotChatMessage>, ChatDbError> {
        let rows = query!(
            self.db,
            "SELECT id, bot_id, role, content, ts_ms, ts_utc FROM bot_chat_messages WHERE bot_id = ? ORDER BY id DESC LIMIT ?",
            bot_id,
            limit
        )
        .fetch_all::<RawBotChatRow>()
        .await?;
        let mut items: Vec<BotChatMessage> = rows.into_iter().map(BotChatMessage::from).collect();
        items.reverse();
        Ok(items)
    }

    /// Appends an internal run trace entry (plain `AgentEvent::Text`, tool call, etc.).
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn append_bot_trace_entry(
        &self,
        bot_id: &str,
        kind: &str,
        content: &str,
    ) -> Result<BotTraceEntry, ChatDbError> {
        let ts_utc = format_monotonic_utc(jiff::Timestamp::now().as_millisecond());
        query!(
            self.db,
            "INSERT INTO bot_trace_entries (bot_id, kind, content, ts_utc) VALUES (?, ?, ?, ?)",
            bot_id,
            kind,
            content,
            ts_utc.as_str()
        )
        .execute()
        .await?;
        let row = query!(
            self.db,
            "SELECT id, bot_id, kind, content, ts_utc FROM bot_trace_entries WHERE bot_id = ? ORDER BY id DESC LIMIT 1",
            bot_id
        )
        .fetch_one::<RawBotTraceRow>()
        .await?;
        Ok(BotTraceEntry::from(row))
    }

    /// Lists internal run trace entries in chronological order.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn list_bot_trace_entries(
        &self,
        bot_id: &str,
        limit: i64,
    ) -> Result<Vec<BotTraceEntry>, ChatDbError> {
        let rows = query!(
            self.db,
            "SELECT id, bot_id, kind, content, ts_utc FROM bot_trace_entries WHERE bot_id = ? ORDER BY id DESC LIMIT ?",
            bot_id,
            limit
        )
        .fetch_all::<RawBotTraceRow>()
        .await?;
        let mut items: Vec<BotTraceEntry> = rows.into_iter().map(BotTraceEntry::from).collect();
        items.reverse();
        Ok(items)
    }

    // ── Bot Context Snapshot & SeenMemoryLedger ─────────────────

    /// Persists a turn-boundary context checkpoint for `bot_id`'s active
    /// batch: writes the snapshot and stamps the `checkpointed_ops` watermark
    /// (counting that batch's journaled rows) plus clears `recall`, which the
    /// checkpoint already folded into context — all in one transaction.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure or when no matching active
    /// batch exists; the previously stored snapshot then stays untouched.
    pub async fn checkpoint_bot_batch(
        &self,
        bot_id: &str,
        batch_id: i64,
        checkpoint: &aither_agent::AgentCheckpoint,
        seen_memory: &SeenMemoryLedger,
    ) -> Result<(), ChatDbError> {
        let mut tx = self.db.begin().await?;
        Self::save_bot_snapshot_tx(&mut tx, bot_id, checkpoint, seen_memory).await?;
        let affected = query!(
            tx,
            "UPDATE bot_active_batches SET checkpointed_ops = (SELECT count(*) FROM bot_operations WHERE bot_id = ? AND batch_id = ?), recall = NULL WHERE bot_id = ? AND batch_id = ?",
            bot_id,
            batch_id,
            bot_id,
            batch_id
        )
        .execute()
        .await?
        .rows_written;
        if affected != 1 {
            return Err(ChatDbError::Storage(format!(
                "batch {batch_id} for bot {bot_id} matched {affected} active rows while checkpointing"
            )));
        }
        tx.commit().await?;
        Ok(())
    }

    /// Loads a bot's persisted `AgentCheckpoint` and `SeenMemoryLedger`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] when storage fails or format version mismatches.
    pub async fn get_bot_context_snapshot(
        &self,
        bot_id: &str,
    ) -> Result<Option<StoredBotContextSnapshot>, ChatDbError> {
        let Some(row) = query!(
            self.db,
            "SELECT format_version, checkpoint_blob, seen_memory_json, updated_at FROM bot_context_snapshots WHERE bot_id = ?",
            bot_id
        )
        .fetch_optional::<RawBotSnapshotRow>()
        .await?
        else {
            return Ok(None);
        };
        if row.format_version != CONTEXT_SNAPSHOT_FORMAT {
            return Err(storage_error(format!(
                "bot context snapshot for {bot_id} has format {}, expected {CONTEXT_SNAPSHOT_FORMAT}",
                row.format_version
            )));
        }
        let checkpoint = rmp_serde::from_slice::<aither_agent::AgentCheckpoint>(
            &row.checkpoint_blob,
        )
        .map_err(|error| {
            storage_error(format!(
                "failed to decode bot checkpoint for {bot_id}: {error}"
            ))
        })?;
        let seen_memory =
            serde_json::from_str::<SeenMemoryLedger>(&row.seen_memory_json).unwrap_or_default();
        Ok(Some(StoredBotContextSnapshot {
            checkpoint,
            seen_memory,
            updated_at: row.updated_at,
        }))
    }

    // ── Delegated Workers & Timestamped Transcript ──────────────

    /// Inserts a newly spawned delegated worker row.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn create_bot_delegate(
        &self,
        params: NewBotDelegate<'_>,
    ) -> Result<BotDelegateSummary, ChatDbError> {
        let now = jiff::Timestamp::now().to_string();
        let worktrees_json = serde_json::to_string(params.granted_worktrees)
            .map_err(|error| storage_error(format!("failed to encode worktrees: {error}")))?;
        query!(
            self.db,
            "INSERT INTO bot_delegates (agent_id, bot_id, name, definition, work_dir, granted_worktrees_json, status, active_command, elapsed_ms, prompt_tokens, completion_tokens, checkpoint_blob, checkpoint_format, last_output, last_ts_ms, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, NULL, 0, 0, 0, NULL, NULL, NULL, 0, ?, ?)",
            params.agent_id,
            params.bot_id,
            params.name,
            params.definition,
            params.work_dir,
            worktrees_json.as_str(),
            BotDelegateStatus::Running.as_str(),
            now.as_str(),
            now.as_str()
        )
        .execute()
        .await?;
        self.get_bot_delegate(params.agent_id)
            .await?
            .ok_or_else(|| storage_error("inserted bot delegate not found"))
    }

    /// Gets one delegated worker summary by `agent_id`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn get_bot_delegate(
        &self,
        agent_id: &str,
    ) -> Result<Option<BotDelegateSummary>, ChatDbError> {
        let row = query!(
            self.db,
            "SELECT agent_id, bot_id, name, definition, work_dir, granted_worktrees_json, status, active_command, elapsed_ms, prompt_tokens, completion_tokens, last_output, created_at, updated_at FROM bot_delegates WHERE agent_id = ?",
            agent_id
        )
        .fetch_optional::<RawBotDelegateRow>()
        .await?;
        row.map(BotDelegateSummary::try_from).transpose()
    }

    /// Lists all delegated workers belonging to `bot_id`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn list_bot_delegates(
        &self,
        bot_id: &str,
    ) -> Result<Vec<BotDelegateSummary>, ChatDbError> {
        let rows = query!(
            self.db,
            "SELECT agent_id, bot_id, name, definition, work_dir, granted_worktrees_json, status, active_command, elapsed_ms, prompt_tokens, completion_tokens, last_output, created_at, updated_at FROM bot_delegates WHERE bot_id = ? ORDER BY updated_at DESC",
            bot_id
        )
        .fetch_all::<RawBotDelegateRow>()
        .await?;
        rows.into_iter().map(BotDelegateSummary::try_from).collect()
    }

    /// Updates a delegated worker's live metrics, status, active command, and optional checkpoint.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage or encoding failure.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_bot_delegate_state(
        &self,
        agent_id: &str,
        status: BotDelegateStatus,
        active_command: Option<&str>,
        elapsed_ms: i64,
        prompt_tokens: i64,
        completion_tokens: i64,
        last_output: Option<&str>,
        checkpoint: Option<&aither_agent::AgentCheckpoint>,
    ) -> Result<(), ChatDbError> {
        let now = jiff::Timestamp::now().to_string();
        if let Some(cp) = checkpoint {
            let blob = rmp_serde::to_vec_named(cp).map_err(|error| {
                storage_error(format!("failed to encode delegate checkpoint: {error}"))
            })?;
            query!(
                self.db,
                "UPDATE bot_delegates SET status = ?, active_command = ?, elapsed_ms = ?, prompt_tokens = ?, completion_tokens = ?, last_output = COALESCE(?, last_output), checkpoint_blob = ?, checkpoint_format = ?, updated_at = ? WHERE agent_id = ?",
                status.as_str(),
                active_command,
                elapsed_ms,
                prompt_tokens,
                completion_tokens,
                last_output,
                blob.as_slice(),
                CONTEXT_SNAPSHOT_FORMAT,
                now.as_str(),
                agent_id
            )
            .execute()
            .await?;
        } else {
            query!(
                self.db,
                "UPDATE bot_delegates SET status = ?, active_command = ?, elapsed_ms = ?, prompt_tokens = ?, completion_tokens = ?, last_output = COALESCE(?, last_output), updated_at = ? WHERE agent_id = ?",
                status.as_str(),
                active_command,
                elapsed_ms,
                prompt_tokens,
                completion_tokens,
                last_output,
                now.as_str(),
                agent_id
            )
            .execute()
            .await?;
        }
        Ok(())
    }

    /// Loads a delegated worker's persisted `AgentCheckpoint` (for `resume_agent`).
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage or decode failure.
    pub async fn get_bot_delegate_checkpoint(
        &self,
        agent_id: &str,
    ) -> Result<Option<aither_agent::AgentCheckpoint>, ChatDbError> {
        let Some(row) = query!(
            self.db,
            "SELECT checkpoint_blob, checkpoint_format FROM bot_delegates WHERE agent_id = ?",
            agent_id
        )
        .fetch_optional::<RawDelegateCheckpointRow>()
        .await?
        else {
            return Ok(None);
        };
        let (Some(blob), Some(format)) = (row.checkpoint_blob, row.checkpoint_format) else {
            return Ok(None);
        };
        if format != CONTEXT_SNAPSHOT_FORMAT {
            return Err(storage_error(format!(
                "delegate checkpoint for {agent_id} has format {format}, expected {CONTEXT_SNAPSHOT_FORMAT}"
            )));
        }
        let cp =
            rmp_serde::from_slice::<aither_agent::AgentCheckpoint>(&blob).map_err(|error| {
                storage_error(format!(
                    "failed to decode delegate checkpoint for {agent_id}: {error}"
                ))
            })?;
        Ok(Some(cp))
    }

    /// Appends a timestamped message to a delegated worker's transcript with a
    /// strictly monotonic UTC key so `read_agent` and `store_fact` can cite it.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn append_bot_delegate_message(
        &self,
        agent_id: &str,
        bot_id: &str,
        role: &str,
        content: &str,
    ) -> Result<BotDelegateMessageRow, ChatDbError> {
        let now = jiff::Timestamp::now();
        let mut tx = self.db.begin().await?;
        let last = query!(
            tx,
            "SELECT last_ts_ms AS value FROM bot_delegates WHERE agent_id = ?",
            agent_id
        )
        .fetch_optional::<I64ValueRow>()
        .await?
        .map_or(0, |row| row.value);
        let ts_ms = next_monotonic_ts_ms(now, last);
        let ts_utc = format_monotonic_utc(ts_ms);
        query!(
            tx,
            "UPDATE bot_delegates SET last_ts_ms = ? WHERE agent_id = ?",
            ts_ms,
            agent_id
        )
        .execute()
        .await?;
        query!(
            tx,
            "INSERT INTO bot_delegate_messages (agent_id, bot_id, role, content, ts_ms, ts_utc) VALUES (?, ?, ?, ?, ?, ?)",
            agent_id,
            bot_id,
            role,
            content,
            ts_ms,
            ts_utc.as_str()
        )
        .execute()
        .await?;
        let row = query!(
            tx,
            "SELECT id, agent_id, bot_id, role, content, ts_ms, ts_utc FROM bot_delegate_messages WHERE agent_id = ? AND ts_ms = ?",
            agent_id,
            ts_ms
        )
        .fetch_one::<RawBotDelegateMessageRow>()
        .await?;
        tx.commit().await?;
        Ok(BotDelegateMessageRow::from(row))
    }

    /// Lists the last `tail` messages of a delegated worker in chronological order.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn list_bot_delegate_messages(
        &self,
        agent_id: &str,
        tail: i64,
    ) -> Result<Vec<BotDelegateMessageRow>, ChatDbError> {
        let rows = query!(
            self.db,
            "SELECT id, agent_id, bot_id, role, content, ts_ms, ts_utc FROM bot_delegate_messages WHERE agent_id = ? ORDER BY ts_ms DESC LIMIT ?",
            agent_id,
            tail
        )
        .fetch_all::<RawBotDelegateMessageRow>()
        .await?;
        let mut items: Vec<BotDelegateMessageRow> =
            rows.into_iter().map(BotDelegateMessageRow::from).collect();
        items.reverse();
        Ok(items)
    }

    /// Resolves a delegated worker message by `(bot_id, agent_id, source_time)`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn find_bot_delegate_message_by_time(
        &self,
        bot_id: &str,
        agent_id: &str,
        source_time: &str,
    ) -> Result<Option<BotDelegateMessageRow>, ChatDbError> {
        if let Some(row) = query!(
            self.db,
            "SELECT id, agent_id, bot_id, role, content, ts_ms, ts_utc FROM bot_delegate_messages WHERE bot_id = ? AND agent_id = ? AND ts_utc = ?",
            bot_id,
            agent_id,
            source_time
        )
        .fetch_optional::<RawBotDelegateMessageRow>()
        .await?
        {
            return Ok(Some(BotDelegateMessageRow::from(row)));
        }
        if let Ok(ts_ms) = parse_utc_to_ms(source_time)
            && let Some(row) = query!(
                self.db,
                "SELECT id, agent_id, bot_id, role, content, ts_ms, ts_utc FROM bot_delegate_messages WHERE bot_id = ? AND agent_id = ? AND ts_ms = ?",
                bot_id,
                agent_id,
                ts_ms
            )
            .fetch_optional::<RawBotDelegateMessageRow>()
            .await?
        {
            return Ok(Some(BotDelegateMessageRow::from(row)));
        }
        Ok(None)
    }

    // ── Supervised Sessions ─────────────────────────────────────

    /// Records that `bot_id` supervises `session_id`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn register_bot_supervised_session(
        &self,
        bot_id: &str,
        session_id: &str,
    ) -> Result<(), ChatDbError> {
        let now = jiff::Timestamp::now().to_string();
        query!(
            self.db,
            "INSERT INTO bot_supervised_sessions (session_id, bot_id, created_at) VALUES (?, ?, ?) ON CONFLICT(session_id) DO UPDATE SET bot_id = excluded.bot_id",
            session_id,
            bot_id,
            now.as_str()
        )
        .execute()
        .await?;
        Ok(())
    }

    /// Returns the supervising `bot_id` for `session_id`, if any.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn supervising_bot_for_session(
        &self,
        session_id: &str,
    ) -> Result<Option<String>, ChatDbError> {
        let row = query!(
            self.db,
            "SELECT bot_id AS value FROM bot_supervised_sessions WHERE session_id = ?",
            session_id
        )
        .fetch_optional::<StringValueRow>()
        .await?;
        Ok(row.map(|r| r.value))
    }

    /// Lists session ids supervised by `bot_id`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn list_bot_supervised_sessions(
        &self,
        bot_id: &str,
    ) -> Result<Vec<String>, ChatDbError> {
        let rows = query!(
            self.db,
            "SELECT session_id AS value FROM bot_supervised_sessions WHERE bot_id = ? ORDER BY created_at DESC",
            bot_id
        )
        .fetch_all::<StringValueRow>()
        .await?;
        Ok(rows.into_iter().map(|r| r.value).collect())
    }

    // ── Bot Approvals ───────────────────────────────────────────

    /// Persists a newly created bot-routed approval request.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn create_bot_approval(
        &self,
        params: NewBotApproval<'_>,
    ) -> Result<BotApprovalItem, ChatDbError> {
        let now = jiff::Timestamp::now().to_string();
        query!(
            self.db,
            "INSERT INTO bot_approvals (request_id, bot_id, requester_kind, requester_id, gate, subject, reason, status, decision_note, created_at, resolved_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL)",
            params.request_id,
            params.bot_id,
            params.requester_kind,
            params.requester_id,
            params.gate.as_str(),
            params.subject,
            params.reason,
            params.status.as_str(),
            params.decision_note,
            now.as_str()
        )
        .execute()
        .await?;
        self.get_bot_approval(params.request_id)
            .await?
            .ok_or_else(|| storage_error("inserted bot approval not found"))
    }

    /// Looks up one bot approval by `request_id`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn get_bot_approval(
        &self,
        request_id: &str,
    ) -> Result<Option<BotApprovalItem>, ChatDbError> {
        let row = query!(
            self.db,
            "SELECT request_id, bot_id, requester_kind, requester_id, gate, subject, reason, status, decision_note, created_at, resolved_at FROM bot_approvals WHERE request_id = ?",
            request_id
        )
        .fetch_optional::<RawBotApprovalRow>()
        .await?;
        row.map(BotApprovalItem::try_from).transpose()
    }

    /// Compare-and-swap update of a bot approval's status and note: the row is
    /// written only while it still holds `expected`, which must be `pending_bot`
    /// or `escalated` (resolved rows can never transition again). Returns `None`
    /// when the guard did not hold, meaning another decider already won.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn update_bot_approval_status(
        &self,
        request_id: &str,
        expected: BotApprovalStatus,
        status: BotApprovalStatus,
        decision_note: Option<&str>,
    ) -> Result<Option<BotApprovalItem>, ChatDbError> {
        let resolved_at = matches!(
            status,
            BotApprovalStatus::Approved | BotApprovalStatus::Denied
        )
        .then(|| jiff::Timestamp::now().to_string());
        let row = query!(
            self.db,
            "UPDATE bot_approvals SET status = ?, decision_note = COALESCE(?, decision_note), resolved_at = ? WHERE request_id = ? AND status = ? AND status IN ('pending_bot', 'escalated') RETURNING request_id, bot_id, requester_kind, requester_id, gate, subject, reason, status, decision_note, created_at, resolved_at",
            status.as_str(),
            decision_note,
            resolved_at.as_deref(),
            request_id,
            expected.as_str()
        )
        .fetch_optional::<RawBotApprovalRow>()
        .await?;
        row.map(BotApprovalItem::try_from).transpose()
    }

    /// Denies a bot approval request whose requester stopped while waiting,
    /// moving `pending_bot` or `escalated` straight to `denied`. Returns the
    /// updated request, or `None` when a decider already resolved it.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn deny_stopped_bot_approval(
        &self,
        request_id: &str,
        note: &str,
    ) -> Result<Option<BotApprovalItem>, ChatDbError> {
        let resolved_at = jiff::Timestamp::now().to_string();
        let row = query!(
            self.db,
            "UPDATE bot_approvals SET status = 'denied', decision_note = ?, resolved_at = ? WHERE request_id = ? AND status IN ('pending_bot', 'escalated') RETURNING request_id, bot_id, requester_kind, requester_id, gate, subject, reason, status, decision_note, created_at, resolved_at",
            note,
            resolved_at.as_str(),
            request_id
        )
        .fetch_optional::<RawBotApprovalRow>()
        .await?;
        row.map(BotApprovalItem::try_from).transpose()
    }

    /// Lists approvals for `bot_id` (pending/escalated first, newest first).
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn list_bot_approvals(
        &self,
        bot_id: &str,
    ) -> Result<Vec<BotApprovalItem>, ChatDbError> {
        let rows = query!(
            self.db,
            "SELECT request_id, bot_id, requester_kind, requester_id, gate, subject, reason, status, decision_note, created_at, resolved_at FROM bot_approvals WHERE bot_id = ? ORDER BY created_at DESC LIMIT 100",
            bot_id
        )
        .fetch_all::<RawBotApprovalRow>()
        .await?;
        rows.into_iter().map(BotApprovalItem::try_from).collect()
    }

    // ── Bot Schedules ───────────────────────────────────────────

    /// Creates a bot schedule (`once` or `cron`).
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn create_bot_schedule(
        &self,
        params: NewBotSchedule<'_>,
    ) -> Result<BotScheduleItem, ChatDbError> {
        let now = jiff::Timestamp::now().to_string();
        query!(
            self.db,
            "INSERT INTO bot_schedules (id, bot_id, name, kind, cron_expression, run_at, prompt, enabled, next_fire_at, last_fired_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, 1, ?, NULL, ?, ?)",
            params.id,
            params.bot_id,
            params.name,
            params.kind,
            params.cron_expression,
            params.run_at,
            params.prompt,
            params.next_fire_at,
            now.as_str(),
            now.as_str()
        )
        .execute()
        .await?;
        self.get_bot_schedule(params.id)
            .await?
            .ok_or_else(|| storage_error("inserted bot schedule not found"))
    }

    /// Gets one bot schedule by id.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn get_bot_schedule(
        &self,
        schedule_id: &str,
    ) -> Result<Option<BotScheduleItem>, ChatDbError> {
        let row = query!(
            self.db,
            "SELECT id, bot_id, name, kind, cron_expression, run_at, prompt, enabled, next_fire_at, last_fired_at FROM bot_schedules WHERE id = ?",
            schedule_id
        )
        .fetch_optional::<RawBotScheduleRow>()
        .await?;
        Ok(row.map(BotScheduleItem::from))
    }

    /// Lists all schedules owned by `bot_id`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn list_bot_schedules(
        &self,
        bot_id: &str,
    ) -> Result<Vec<BotScheduleItem>, ChatDbError> {
        let rows = query!(
            self.db,
            "SELECT id, bot_id, name, kind, cron_expression, run_at, prompt, enabled, next_fire_at, last_fired_at FROM bot_schedules WHERE bot_id = ? ORDER BY created_at ASC",
            bot_id
        )
        .fetch_all::<RawBotScheduleRow>()
        .await?;
        Ok(rows.into_iter().map(BotScheduleItem::from).collect())
    }

    /// Lists enabled schedules whose `next_fire_at <= now_iso`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn list_due_bot_schedules(
        &self,
        now_iso: &str,
    ) -> Result<Vec<BotScheduleItem>, ChatDbError> {
        let rows = query!(
            self.db,
            "SELECT id, bot_id, name, kind, cron_expression, run_at, prompt, enabled, next_fire_at, last_fired_at FROM bot_schedules WHERE enabled = 1 AND next_fire_at IS NOT NULL AND next_fire_at <= ? ORDER BY next_fire_at ASC",
            now_iso
        )
        .fetch_all::<RawBotScheduleRow>()
        .await?;
        Ok(rows.into_iter().map(BotScheduleItem::from).collect())
    }

    /// Advances a fired schedule's `last_fired_at`, `next_fire_at`, and `enabled`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn advance_bot_schedule(
        &self,
        schedule_id: &str,
        fired_at: &str,
        next_fire_at: Option<&str>,
        enabled: bool,
    ) -> Result<(), ChatDbError> {
        let now = jiff::Timestamp::now().to_string();
        query!(
            self.db,
            "UPDATE bot_schedules SET last_fired_at = ?, next_fire_at = ?, enabled = ?, updated_at = ? WHERE id = ?",
            fired_at,
            next_fire_at,
            enabled,
            now.as_str(),
            schedule_id
        )
        .execute()
        .await?;
        Ok(())
    }

    /// Deletes a bot schedule by id (scoped to `bot_id`).
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn delete_bot_schedule(
        &self,
        bot_id: &str,
        schedule_id: &str,
    ) -> Result<bool, ChatDbError> {
        let exists = self
            .get_bot_schedule(schedule_id)
            .await?
            .is_some_and(|s| s.bot_id == bot_id);
        if !exists {
            return Ok(false);
        }
        query!(
            self.db,
            "DELETE FROM bot_schedules WHERE id = ? AND bot_id = ?",
            schedule_id,
            bot_id
        )
        .execute()
        .await?;
        Ok(true)
    }

    // ── Serial store_fact Queue ─────────────────────────────────

    /// Enqueues a `store_fact` request into the bot's durable FIFO queue in
    /// one transaction, binding it to the journal `operation_id` that issued
    /// it. When a mapping for `(bot_id, operation_id)` already exists the
    /// previously enqueued row is returned instead, so a recovered call can
    /// never queue the same fact twice.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn enqueue_bot_store_fact(
        &self,
        bot_id: &str,
        operation_id: &str,
        fact: &str,
        source_time: &str,
        source_agent: Option<&str>,
    ) -> Result<BotStoreFactRow, ChatDbError> {
        let mut tx = self.db.begin().await?;
        let existing = query!(
            tx,
            "SELECT q.id, q.bot_id, o.operation_id, q.fact, q.source_time, q.source_agent, q.status, q.commit_sha, q.error, q.created_at, q.finished_at FROM bot_fact_operations o JOIN bot_store_fact_queue q ON q.id = o.queue_id WHERE o.bot_id = ? AND o.operation_id = ?",
            bot_id,
            operation_id
        )
        .fetch_optional::<RawStoreFactRow>()
        .await?;
        if let Some(row) = existing {
            tx.commit().await?;
            return Ok(BotStoreFactRow::from(row));
        }
        let now = jiff::Timestamp::now().to_string();
        let mut row = query!(
            tx,
            "INSERT INTO bot_store_fact_queue (bot_id, fact, source_time, source_agent, status, created_at) VALUES (?, ?, ?, ?, 'pending', ?) RETURNING id, bot_id, NULL AS operation_id, fact, source_time, source_agent, status, commit_sha, error, created_at, finished_at",
            bot_id,
            fact,
            source_time,
            source_agent,
            now.as_str()
        )
        .fetch_one::<RawStoreFactRow>()
        .await?;
        query!(
            tx,
            "INSERT INTO bot_fact_operations (queue_id, bot_id, operation_id) VALUES (?, ?, ?)",
            row.id,
            bot_id,
            operation_id
        )
        .execute()
        .await?;
        tx.commit().await?;
        row.operation_id = Some(operation_id.to_string());
        Ok(BotStoreFactRow::from(row))
    }

    /// Returns the queue row bound to journal `operation_id`, if the
    /// `store_fact` call it belongs to already enqueued durably.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn bot_fact_operation(
        &self,
        bot_id: &str,
        operation_id: &str,
    ) -> Result<Option<BotStoreFactRow>, ChatDbError> {
        let row = query!(
            self.db,
            "SELECT q.id, q.bot_id, o.operation_id, q.fact, q.source_time, q.source_agent, q.status, q.commit_sha, q.error, q.created_at, q.finished_at FROM bot_fact_operations o JOIN bot_store_fact_queue q ON q.id = o.queue_id WHERE o.bot_id = ? AND o.operation_id = ?",
            bot_id,
            operation_id
        )
        .fetch_optional::<RawStoreFactRow>()
        .await?;
        Ok(row.map(BotStoreFactRow::from))
    }

    /// Returns the next pending `store_fact` item in FIFO order for `bot_id`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn next_pending_bot_store_fact(
        &self,
        bot_id: &str,
    ) -> Result<Option<BotStoreFactRow>, ChatDbError> {
        let row = query!(
            self.db,
            "SELECT q.id, q.bot_id, o.operation_id, q.fact, q.source_time, q.source_agent, q.status, q.commit_sha, q.error, q.created_at, q.finished_at FROM bot_store_fact_queue q LEFT JOIN bot_fact_operations o ON o.queue_id = q.id WHERE q.bot_id = ? AND q.status = 'pending' ORDER BY q.id ASC LIMIT 1",
            bot_id
        )
        .fetch_optional::<RawStoreFactRow>()
        .await?;
        Ok(row.map(BotStoreFactRow::from))
    }

    /// Marks a pending `store_fact` queue row rejected with `error`.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure or when the row is not
    /// pending anymore.
    pub async fn fail_bot_store_fact(&self, id: i64, error: &str) -> Result<(), ChatDbError> {
        let finished_at = jiff::Timestamp::now().to_string();
        let affected = query!(
            self.db,
            "UPDATE bot_store_fact_queue SET status = 'failed', error = ?, finished_at = ? WHERE id = ? AND status = 'pending'",
            error,
            finished_at.as_str(),
            id
        )
        .execute()
        .await?
        .rows_written;
        if affected != 1 {
            return Err(storage_error(format!(
                "failing store_fact {id} matched {affected} pending rows"
            )));
        }
        Ok(())
    }

    /// Atomically acknowledges one published `store_fact` commit: flips the
    /// still-pending queue row to `done` with its `sha` and records the
    /// published leaf manifest for the search index — changed or new paths
    /// upsert `dirty = 1`, disappeared paths become `hash = NULL` tombstones
    /// (`dirty = 1`), and already-dirty entries stay dirty until the index
    /// worker acknowledges them.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure or when the queue row is
    /// not pending anymore.
    pub async fn complete_bot_store_fact(
        &self,
        item: &BotStoreFactRow,
        sha: &str,
        hashes: &std::collections::HashMap<String, String>,
    ) -> Result<(), ChatDbError> {
        let mut tx = self.db.begin().await?;
        let affected = query!(
            tx,
            "UPDATE bot_store_fact_queue SET status = 'done', commit_sha = ?, finished_at = ? WHERE id = ? AND status = 'pending'",
            sha,
            jiff::Timestamp::now().to_string().as_str(),
            item.id
        )
        .execute()
        .await?
        .rows_written;
        if affected != 1 {
            return Err(storage_error(format!(
                "completing store_fact {} for bot {} matched {affected} pending rows",
                item.id, item.bot_id
            )));
        }
        Self::write_bot_memory_manifest_tx(&mut tx, &item.bot_id, hashes, false).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Seeds `bot_memory_index` from the existing live memory tree so the
    /// durable index outbox covers installs that predate it — every live
    /// leaf becomes a dirty upsert (a full refresh, as the old startup sync
    /// did) and every recorded leaf missing from the live tree becomes a
    /// dirty tombstone.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn seed_bot_memory_index(
        &self,
        bot_id: &str,
        hashes: &std::collections::HashMap<String, String>,
    ) -> Result<(), ChatDbError> {
        let mut tx = self.db.begin().await?;
        Self::write_bot_memory_manifest_tx(&mut tx, bot_id, hashes, true).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Writes the desired leaf manifest inside `tx`: `refresh` marks every
    /// supplied leaf dirty (the startup full refresh), while an incremental
    /// write only dirties leaves whose hash changed; any stored leaf absent
    /// from `hashes` becomes a `hash = NULL` tombstone.
    async fn write_bot_memory_manifest_tx(
        tx: &mut skyzen_services::DbTransaction,
        bot_id: &str,
        hashes: &std::collections::HashMap<String, String>,
        refresh: bool,
    ) -> Result<(), ChatDbError> {
        let stored = query!(
            tx,
            "SELECT path, hash FROM bot_memory_index WHERE bot_id = ?",
            bot_id
        )
        .fetch_all::<PathHashRow>()
        .await?;
        let stored_map: std::collections::HashMap<&str, Option<&str>> = stored
            .iter()
            .map(|row| (row.path.as_str(), row.hash.as_deref()))
            .collect();
        for (path, hash) in hashes {
            if refresh || stored_map.get(path.as_str()) != Some(&Some(hash.as_str())) {
                query!(
                    tx,
                    "INSERT INTO bot_memory_index (bot_id, path, hash, dirty) VALUES (?, ?, ?, 1) ON CONFLICT(bot_id, path) DO UPDATE SET hash = excluded.hash, dirty = 1",
                    bot_id,
                    path.as_str(),
                    hash.as_str()
                )
                .execute()
                .await?;
            }
        }
        for row in &stored {
            if !hashes.contains_key(&row.path) && row.hash.is_some() {
                query!(
                    tx,
                    "UPDATE bot_memory_index SET hash = NULL, dirty = 1 WHERE bot_id = ? AND path = ?",
                    bot_id,
                    row.path.as_str()
                )
                .execute()
                .await?;
            }
        }
        Ok(())
    }

    /// Returns every dirty `bot_memory_index` row `(path, desired hash)` —
    /// `None` marks a tombstone the index must delete.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn pending_bot_memory_index(
        &self,
        bot_id: &str,
    ) -> Result<Vec<(String, Option<String>)>, ChatDbError> {
        let rows = query!(
            self.db,
            "SELECT path, hash FROM bot_memory_index WHERE bot_id = ? AND dirty = 1 ORDER BY path",
            bot_id
        )
        .fetch_all::<PathHashRow>()
        .await?;
        Ok(rows.into_iter().map(|row| (row.path, row.hash)).collect())
    }

    /// Acknowledges one applied index change: a leaf upsert clears `dirty`
    /// only while the recorded hash still matches what was applied, and a
    /// tombstone (`hash = NULL`) is deleted only while no newer manifest
    /// rewrite reverted it.
    ///
    /// # Errors
    /// Returns [`ChatDbError`] on storage failure.
    pub async fn ack_bot_memory_index(
        &self,
        bot_id: &str,
        path: &str,
        hash: Option<&str>,
    ) -> Result<(), ChatDbError> {
        match hash {
            Some(hash) => {
                query!(
                    self.db,
                    "UPDATE bot_memory_index SET dirty = 0 WHERE bot_id = ? AND path = ? AND dirty = 1 AND hash = ?",
                    bot_id,
                    path,
                    hash
                )
                .execute()
                .await?;
            }
            None => {
                query!(
                    self.db,
                    "DELETE FROM bot_memory_index WHERE bot_id = ? AND path = ? AND dirty = 1 AND hash IS NULL",
                    bot_id,
                    path
                )
                .execute()
                .await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use may_protocol::session_messages::ChatMessage;

    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn bot_inbox_assigns_strictly_monotonic_utc_keys() {
        let dir = tempdir().expect("tempdir");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db");
        let policy = BotApprovalPolicy::default();
        db.create_bot(NewBotRow {
            id: "b1",
            agent_id: "swift-amber-fox",
            name: "Personal Bridge",
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: &policy,
        })
        .await
        .expect("create bot");

        let t0: jiff::Timestamp = "2026-06-15T12:00:00.800Z".parse().expect("ts");
        let e1 = db
            .enqueue_bot_inbox_at(
                NewBotInboxEntry {
                    bot_id: "b1",
                    kind: BotInboxKind::UserMessage,
                    sender_id: Some("user"),
                    sender_name: Some("User"),
                    body: "你好 / こんにちは / 안녕하세요",
                    meta_json: None,
                },
                t0,
            )
            .await
            .expect("e1");
        let e2 = db
            .enqueue_bot_inbox_at(
                NewBotInboxEntry {
                    bot_id: "b1",
                    kind: BotInboxKind::UserMessage,
                    sender_id: Some("user"),
                    sender_name: Some("User"),
                    body: "same-second burst",
                    meta_json: None,
                },
                t0,
            )
            .await
            .expect("e2");
        let earlier: jiff::Timestamp = "2026-06-15T11:59:50Z".parse().expect("ts");
        let e3 = db
            .enqueue_bot_inbox_at(
                NewBotInboxEntry {
                    bot_id: "b1",
                    kind: BotInboxKind::ScheduleWake,
                    sender_id: None,
                    sender_name: None,
                    body: "clock stepped back",
                    meta_json: None,
                },
                earlier,
            )
            .await
            .expect("e3");
        let t1: jiff::Timestamp = "2026-06-15T12:00:01.200Z".parse().expect("ts");
        let e4 = db
            .enqueue_bot_inbox_at(
                NewBotInboxEntry {
                    bot_id: "b1",
                    kind: BotInboxKind::AgentMessage,
                    sender_id: Some("session-1"),
                    sender_name: Some("Session 1"),
                    body: "next whole second",
                    meta_json: None,
                },
                t1,
            )
            .await
            .expect("e4");

        assert_eq!(e1.ts_utc, "2026-06-15T12:00:00Z");
        assert_eq!(e2.ts_utc, "2026-06-15T12:00:00.001Z");
        assert_eq!(e3.ts_utc, "2026-06-15T12:00:00.002Z");
        assert_eq!(e4.ts_utc, "2026-06-15T12:00:01Z");
        assert!(e1.ts_ms < e2.ts_ms && e2.ts_ms < e3.ts_ms && e3.ts_ms < e4.ts_ms);

        let found = db
            .find_bot_inbox_by_time("b1", &e1.ts_utc)
            .await
            .expect("lookup")
            .expect("present");
        assert_eq!(found.body, "你好 / こんにちは / 안녕하세요");

        let pending = db.pending_bot_inbox("b1").await.expect("pending");
        assert_eq!(pending.len(), 4);
        assert_eq!(db.count_unconsumed_bot_inbox("b1").await.expect("count"), 4);
    }

    /// `begin_bot_batch` consumes only through the batch's last inbox id and
    /// rolls everything back when a mid-transaction failure fires; a later
    /// arrival beyond the high-water id stays unconsumed.
    #[tokio::test]
    async fn bot_batch_begin_commits_and_rolls_back_atomically() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("history.db");
        let db = ChatDb::open(&path).await.expect("db");
        let policy = BotApprovalPolicy::default();
        db.create_bot(NewBotRow {
            id: "b1",
            agent_id: "swift-amber-fox",
            name: "Personal Bridge",
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: &policy,
        })
        .await
        .expect("create bot");

        db.enqueue_bot_inbox(NewBotInboxEntry {
            bot_id: "b1",
            kind: BotInboxKind::UserMessage,
            sender_id: Some("user"),
            sender_name: Some("User"),
            body: "first",
            meta_json: None,
        })
        .await
        .expect("e1");
        let two = db
            .enqueue_bot_inbox(NewBotInboxEntry {
                bot_id: "b1",
                kind: BotInboxKind::UserMessage,
                sender_id: Some("user"),
                sender_name: Some("User"),
                body: "second",
                meta_json: None,
            })
            .await
            .expect("e2");

        // A checkpoint of one user message: the batch id is the LAST id read.
        let pending = db.pending_bot_inbox("b1").await.expect("pending");
        assert_eq!(pending.len(), 2);
        let checkpoint = aither_agent::AgentCheckpoint {
            context: aither_agent::ContextCheckpoint::new(None, Vec::new()),
            tool_surface_hash: "test".to_string(),
            context_window: aither_agent::ContextWindowSnapshot {
                phase: aither_agent::ContextWindowPhase::Stable,
                metrics: aither_agent::ContextWindowMetrics {
                    usage_fraction: 0.0,
                    context_window: 0,
                    estimated_tokens: 0,
                    chars_per_token: 0.0,
                    system_block_count: 0,
                    recent_message_count: 0,
                    recent_system_message_count: 0,
                    has_handoff: false,
                    has_staged_system_updates: false,
                    prompt_cache_epoch: 0,
                },
                messages: Vec::new(),
            },
        };
        let seen = SeenMemoryLedger::default();
        db.begin_bot_batch(
            "b1",
            &BotActiveBatch {
                batch_id: two.id,
                needs_reply: true,
                recall: Some("memories".to_string()),
                checkpointed_ops: 0,
            },
            &checkpoint,
            &seen,
            pending.len(),
        )
        .await
        .expect("begin batch");
        assert_eq!(db.count_unconsumed_bot_inbox("b1").await.expect("count"), 0);
        assert_eq!(
            db.active_bot_batch("b1").await.expect("active"),
            Some(BotActiveBatch {
                batch_id: two.id,
                needs_reply: true,
                recall: Some("memories".to_string()),
                checkpointed_ops: 0,
            })
        );

        // A journaled call finishes exactly once; a second finish is refused.
        db.begin_bot_operation("b1", two.id, "may_1_1", "send_message", "{}")
            .await
            .expect("begin op");
        db.finish_bot_operation("b1", two.id, "may_1_1", "{\"text\":\"ok\"}")
            .await
            .expect("finish op");
        assert!(
            db.finish_bot_operation("b1", two.id, "may_1_1", "{\"text\":\"again\"}")
                .await
                .is_err(),
            "a finished operation must not be overwritten"
        );
        assert_eq!(db.bot_operations("b1", two.id).await.expect("ops").len(), 1);

        // Completing with a stale batch id rolls back too, then the first
        // batch completes — so no active row conflicts with the next begin:
        // the trigger below is that transaction's only failure cause.
        assert!(
            db.complete_bot_batch("b1", 9_999, &checkpoint, &seen)
                .await
                .is_err(),
            "a stale batch id must not clear the active row"
        );
        db.complete_bot_batch("b1", two.id, &checkpoint, &seen)
            .await
            .expect("complete");
        assert!(db.active_bot_batch("b1").await.expect("active").is_none());

        // A schema-level trigger on this temp db (not connection-local TEMP)
        // trips inside `begin_bot_batch`'s transaction no matter which pooled
        // connection executes it.
        db.execute_for_test(
            "CREATE TRIGGER fail_active_insert BEFORE INSERT ON bot_active_batches BEGIN SELECT RAISE(ABORT, 'forced failure'); END",
        )
        .await
        .expect("install trigger");
        db.enqueue_bot_inbox(NewBotInboxEntry {
            bot_id: "b1",
            kind: BotInboxKind::UserMessage,
            sender_id: Some("user"),
            sender_name: Some("User"),
            body: "next batch member",
            meta_json: None,
        })
        .await
        .expect("e3");
        let pending = db.pending_bot_inbox("b1").await.expect("pending");
        assert_eq!(pending.len(), 1);
        // The late message lands between the pending read and the begin: its
        // id is beyond the batch's high-water mark and must stay unconsumed.
        db.enqueue_bot_inbox(NewBotInboxEntry {
            bot_id: "b1",
            kind: BotInboxKind::UserMessage,
            sender_id: Some("user"),
            sender_name: Some("User"),
            body: "beyond the high-water mark",
            meta_json: None,
        })
        .await
        .expect("e4");
        let checkpoint_v2 = aither_agent::AgentCheckpoint {
            tool_surface_hash: "distinct-second-attempt".to_string(),
            ..checkpoint
        };
        assert!(
            db.begin_bot_batch(
                "b1",
                &BotActiveBatch {
                    batch_id: pending[0].id,
                    needs_reply: false,
                    recall: None,
                    checkpointed_ops: 0,
                },
                &checkpoint_v2,
                &seen,
                pending.len(),
            )
            .await
            .is_err(),
            "the forced failure must abort the transaction"
        );
        db.execute_for_test("DROP TRIGGER fail_active_insert")
            .await
            .expect("drop trigger");
        assert!(
            db.active_bot_batch("b1").await.expect("active").is_none(),
            "the aborted begin must leave no active batch"
        );
        assert_eq!(
            db.count_unconsumed_bot_inbox("b1").await.expect("count"),
            2,
            "the late arrival beyond the previous high-water mark stays unconsumed"
        );
        assert_eq!(
            db.get_bot_context_snapshot("b1")
                .await
                .expect("snapshot")
                .expect("snapshot")
                .checkpoint
                .tool_surface_hash,
            "test",
            "the aborted begin must not have replaced the stored checkpoint"
        );
    }

    #[tokio::test]
    async fn bot_store_fact_operation_mapping_is_idempotent_and_fifo() {
        let dir = tempdir().expect("tempdir");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db");
        let policy = BotApprovalPolicy::default();
        db.create_bot(NewBotRow {
            id: "b1",
            agent_id: "swift-amber-fox",
            name: "Bridge",
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: &policy,
        })
        .await
        .expect("create bot");

        // Same operation id never enqueues twice.
        let first = db
            .enqueue_bot_store_fact("b1", "may_1_1", "fact one", "t0", None)
            .await
            .expect("enqueue 1");
        let repeat = db
            .enqueue_bot_store_fact("b1", "may_1_1", "fact one", "t0", None)
            .await
            .expect("enqueue repeat");
        assert_eq!(first.id, repeat.id);
        assert_eq!(first.operation_id, "may_1_1");

        let second = db
            .enqueue_bot_store_fact("b1", "may_1_2", "fact two", "t1", None)
            .await
            .expect("enqueue 2");
        assert_ne!(second.id, first.id);

        // Lookup by operation id + FIFO head carries the operation id.
        let mapped = db
            .bot_fact_operation("b1", "may_1_1")
            .await
            .expect("mapping")
            .expect("present");
        assert_eq!(mapped.id, first.id);
        let head = db
            .next_pending_bot_store_fact("b1")
            .await
            .expect("pending")
            .expect("head");
        assert_eq!(head.id, first.id);
        assert_eq!(head.operation_id, "may_1_1");

        // A pre-migration row without a mapping gets a stable legacy id.
        db.execute_for_test(
            "INSERT INTO bot_store_fact_queue (bot_id, fact, source_time, status, created_at) VALUES ('b1', 'old fact', 't', 'pending', 'now')",
        )
        .await
        .expect("legacy row");
        db.complete_bot_store_fact(&first, "sha1", &std::collections::HashMap::new())
            .await
            .expect("complete 1");
        db.complete_bot_store_fact(&second, "sha2", &std::collections::HashMap::new())
            .await
            .expect("complete 2");
        let legacy = db
            .next_pending_bot_store_fact("b1")
            .await
            .expect("pending")
            .expect("legacy head");
        assert_eq!(legacy.operation_id, format!("legacy_{}", legacy.id));
    }

    #[tokio::test]
    async fn bot_memory_index_manifest_and_conditional_acks() {
        let dir = tempdir().expect("tempdir");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db");
        let policy = BotApprovalPolicy::default();
        db.create_bot(NewBotRow {
            id: "b1",
            agent_id: "swift-amber-fox",
            name: "Bridge",
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: &policy,
        })
        .await
        .expect("create bot");

        // Startup seed marks every live leaf dirty.
        db.seed_bot_memory_index(
            "b1",
            &std::collections::HashMap::from([("old.md".to_string(), "h0".to_string())]),
        )
        .await
        .expect("seed");
        assert_eq!(
            db.pending_bot_memory_index("b1").await.expect("pending"),
            vec![("old.md".to_string(), Some("h0".to_string()))]
        );

        // Publishing a commit records the desired manifest: the new leaves go
        // dirty and the vanished `old.md` becomes a tombstone.
        let item = db
            .enqueue_bot_store_fact("b1", "may_9_1", "fact", "t", None)
            .await
            .expect("enqueue");
        db.complete_bot_store_fact(
            &item,
            "sha1",
            &std::collections::HashMap::from([
                ("a.md".to_string(), "h1".to_string()),
                ("b.md".to_string(), "h2".to_string()),
            ]),
        )
        .await
        .expect("complete");
        let pending = db.pending_bot_memory_index("b1").await.expect("pending");
        assert_eq!(
            pending,
            vec![
                ("a.md".to_string(), Some("h1".to_string())),
                ("b.md".to_string(), Some("h2".to_string())),
                ("old.md".to_string(), None),
            ]
        );

        // Acks are conditional on the recorded hash.
        db.ack_bot_memory_index("b1", "a.md", Some("WRONG"))
            .await
            .expect("wrong-hash ack");
        assert!(
            db.pending_bot_memory_index("b1")
                .await
                .expect("pending")
                .iter()
                .any(|(p, _)| p == "a.md"),
            "a mismatched ack must not clear the dirty row"
        );
        db.ack_bot_memory_index("b1", "a.md", Some("h1"))
            .await
            .expect("ack a");
        db.ack_bot_memory_index("b1", "old.md", None)
            .await
            .expect("ack tombstone");
        assert_eq!(
            db.pending_bot_memory_index("b1").await.expect("pending"),
            vec![("b.md".to_string(), Some("h2".to_string()))]
        );

        // The queue row is done exactly once: a second complete fails.
        assert!(
            db.complete_bot_store_fact(&item, "sha1", &std::collections::HashMap::new())
                .await
                .is_err(),
            "a non-pending row must not be re-acknowledged"
        );
    }

    fn report_keyed(turn_key: &str, outcome: BotSessionReportOutcome) -> BotSessionReport {
        BotSessionReport {
            turn_key: turn_key.to_string(),
            outcome,
            pending_entry_id: None,
            detail: None,
        }
    }

    async fn supervised_fixture(db: &ChatDb, session_id: &str) {
        db.create_session(session_id, None, None)
            .await
            .expect("session");
        db.create_bot(NewBotRow {
            id: "b1",
            agent_id: "swift-amber-fox",
            name: "Bot",
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: &BotApprovalPolicy::default(),
        })
        .await
        .expect("bot");
        db.register_bot_supervised_session("b1", session_id)
            .await
            .expect("supervise");
    }

    fn claimed_fence(session_id: &str, run_id: &str) -> RunFence {
        RunFence {
            session_id: session_id.to_string(),
            run_id: run_id.to_string(),
        }
    }

    async fn session_events(db: &ChatDb, bot_id: &str) -> Vec<BotInboxEntry> {
        db.pending_bot_inbox(bot_id)
            .await
            .expect("inbox rows")
            .into_iter()
            .filter(|entry| entry.kind == BotInboxKind::SessionEvent)
            .collect()
    }

    async fn marker_count(db: &ChatDb, session_id: &str) -> i64 {
        query!(
            db.db,
            "SELECT COUNT(*) AS value FROM bot_session_reports WHERE session_id = ?",
            session_id
        )
        .fetch_one::<I64ValueRow>()
        .await
        .expect("count")
        .value
    }

    #[tokio::test]
    async fn bot_session_report_writes_marker_and_event_once_across_reopen() {
        let dir = tempdir().expect("tempdir");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db");
        supervised_fixture(&db, "s1").await;
        let fence = claimed_fence("s1", "run-1");
        assert!(db.claim_session_run(&fence).await.expect("claim"));

        let report = BotSessionReport {
            detail: Some("done here".to_string()),
            ..report_keyed("run:run-1", BotSessionReportOutcome::Completed)
        };
        let bot = db
            .report_supervised_turn_as_run(&fence, &report)
            .await
            .expect("report");
        assert_eq!(bot.as_deref(), Some("b1"));
        let events = session_events(&db, "b1").await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].sender_id.as_deref(), Some("s1"));
        assert!(
            events[0].body.contains("Session s1 completed: done here"),
            "body: {}",
            events[0].body
        );
        let meta: serde_json::Value =
            serde_json::from_str(events[0].meta_json.as_deref().expect("meta")).expect("meta json");
        assert_eq!(meta["turnKey"], "run:run-1");
        assert_eq!(meta["outcome"], "completed");

        // A second report of the same turn — a retry, restart or the outer
        // fallback after the flush's own report — inserts nothing.
        assert_eq!(
            db.report_supervised_turn_as_run(&fence, &report)
                .await
                .expect("second report"),
            None
        );
        assert_eq!(session_events(&db, "b1").await.len(), 1);
        assert_eq!(marker_count(&db, "s1").await, 1);

        let reopened = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("reopen");
        reopened
            .finish_session_run(&fence)
            .await
            .expect("finish run-1");
        let fence2 = claimed_fence("s1", "run-2");
        assert!(reopened.claim_session_run(&fence2).await.expect("claim2"));
        assert_eq!(
            reopened
                .report_supervised_turn_as_run(&fence2, &report)
                .await
                .expect("report after reopen"),
            None,
            "the durable marker deduplicates across reopen"
        );
        assert_eq!(session_events(&reopened, "b1").await.len(), 1);
    }

    #[tokio::test]
    async fn bot_session_report_denies_a_stale_run_and_outcome_bodies() {
        let dir = tempdir().expect("tempdir");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db");
        supervised_fixture(&db, "s1").await;
        let stale = claimed_fence("s1", "run-1");
        assert!(db.claim_session_run(&stale).await.expect("claim"));
        db.finish_session_run(&stale).await.expect("finish run-1");
        let live = claimed_fence("s1", "run-2");
        assert!(db.claim_session_run(&live).await.expect("claim2"));

        assert!(
            db.report_supervised_turn_as_run(
                &stale,
                &report_keyed("run:run-1", BotSessionReportOutcome::Failed),
            )
            .await
            .is_err(),
            "a superseded run cannot report"
        );
        assert_eq!(session_events(&db, "b1").await.len(), 0);

        db.report_supervised_turn_as_run(
            &live,
            &BotSessionReport {
                detail: Some("quota blown".to_string()),
                ..report_keyed("run:run-2", BotSessionReportOutcome::Failed)
            },
        )
        .await
        .expect("failed report");
        db.report_supervised_turn_as_run(
            &live,
            &report_keyed("run:other", BotSessionReportOutcome::Cancelled),
        )
        .await
        .expect("cancelled report");
        let events = session_events(&db, "b1").await;
        assert!(events[0].body.contains("failed: quota blown"));
        assert!(events[1].body.contains("was cancelled"));
        assert!(events[1].ts_ms > events[0].ts_ms, "monotonic ts");
    }

    #[tokio::test]
    async fn bot_session_report_ignores_unsupervised_and_foreign_sessions() {
        let dir = tempdir().expect("tempdir");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db");
        supervised_fixture(&db, "s1").await;
        db.create_session("s2", None, None).await.expect("s2");

        let fence = claimed_fence("s2", "run-1");
        assert!(db.claim_session_run(&fence).await.expect("claim"));
        assert_eq!(
            db.report_supervised_turn_as_run(
                &fence,
                &report_keyed("run:run-1", BotSessionReportOutcome::Completed),
            )
            .await
            .expect("unsupervised"),
            None,
            "an unsupervised session reports nothing"
        );
        assert_eq!(session_events(&db, "b1").await.len(), 0);
        assert_eq!(marker_count(&db, "s2").await, 0);
    }

    #[tokio::test]
    async fn queued_turn_reports_only_once_its_entry_is_settled() {
        let dir = tempdir().expect("tempdir");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db");
        supervised_fixture(&db, "s1").await;
        let fence = claimed_fence("s1", "run-1");
        assert!(db.claim_session_run(&fence).await.expect("claim"));

        db.execute_for_test(
            "INSERT INTO session_pending_message_entries (session_id, delivery_mode, content, created_at) VALUES ('s1', 'queue', 'queued work', '2026-01-01T00:00:00Z')",
        )
        .await
        .expect("pending row");
        let claimed = db
            .claim_next_pending_message(&fence, "s1")
            .await
            .expect("claim")
            .expect("an entry");
        let entry_id = claimed.id.expect("claimed id");
        let report = BotSessionReport {
            pending_entry_id: Some(entry_id),
            ..report_keyed(
                &format!("queue:{entry_id}"),
                BotSessionReportOutcome::Cancelled,
            )
        };
        assert_eq!(
            db.report_supervised_turn_as_run(&fence, &report)
                .await
                .expect("claimed entry"),
            None,
            "a still-claimed entry reports nothing"
        );
        db.release_pending_claim(entry_id, &fence)
            .await
            .expect("release");
        assert_eq!(
            db.report_supervised_turn_as_run(&fence, &report)
                .await
                .expect("released entry"),
            None,
            "an entry released back for retry reports nothing"
        );

        // A permanently failed entry reports failed once settled.
        let claimed = db
            .claim_next_pending_message(&fence, "s1")
            .await
            .expect("reclaim")
            .expect("an entry");
        assert_eq!(claimed.id, Some(entry_id));
        db.fail_pending_claim(entry_id, &fence, "quota")
            .await
            .expect("fail claim");
        let failed_report = BotSessionReport {
            pending_entry_id: Some(entry_id),
            detail: Some("quota".to_string()),
            ..report_keyed(
                &format!("queue:{entry_id}"),
                BotSessionReportOutcome::Failed,
            )
        };
        assert_eq!(
            db.report_supervised_turn_as_run(&fence, &failed_report)
                .await
                .expect("failed entry"),
            Some("b1".to_string())
        );

        // An entry that settled under another session settles nothing here.
        db.create_session("s2", None, None).await.expect("s2");
        db.execute_for_test(
            "INSERT INTO session_pending_message_entries (session_id, delivery_mode, content, created_at, state) VALUES ('s2', 'queue', 'foreign', '2026-01-01T00:00:02Z', 'failed')",
        )
        .await
        .expect("foreign row");
        let foreign_id = query!(
            db.db,
            "SELECT id AS value FROM session_pending_message_entries WHERE session_id = 's2'"
        )
        .fetch_one::<I64ValueRow>()
        .await
        .expect("foreign id")
        .value;
        let foreign = BotSessionReport {
            pending_entry_id: Some(foreign_id),
            ..report_keyed("queue:foreign", BotSessionReportOutcome::Failed)
        };
        assert_eq!(
            db.report_supervised_turn_as_run(&fence, &foreign)
                .await
                .expect("foreign entry"),
            None,
            "an entry id that is not this session's reports nothing"
        );

        // A second queued key in the same run reports separately.
        db.execute_for_test(
            "INSERT INTO session_pending_message_entries (session_id, delivery_mode, content, created_at) VALUES ('s1', 'queue', 'more work', '2026-01-01T00:00:01Z')",
        )
        .await
        .expect("pending row 2");
        let claimed = db
            .claim_next_pending_message(&fence, "s1")
            .await
            .expect("claim")
            .expect("an entry");
        db.commit_pending_entry_as_run(&fence, claimed.id.expect("claimed id"))
            .await
            .expect("commit entry");
        let entry2 = claimed.id.expect("claimed id");
        let report2 = BotSessionReport {
            pending_entry_id: Some(entry2),
            detail: Some("第二份 / 二番目 / 두 번째".to_string()),
            ..report_keyed(
                &format!("queue:{entry2}"),
                BotSessionReportOutcome::Completed,
            )
        };
        assert_eq!(
            db.report_supervised_turn_as_run(&fence, &report2)
                .await
                .expect("committed entry"),
            Some("b1".to_string())
        );
        let events = session_events(&db, "b1").await;
        assert_eq!(events.len(), 2);
        assert!(events[1].body.contains("第二份"));
    }

    #[tokio::test]
    async fn report_rolls_back_atomically_with_the_turn_batch() {
        let dir = tempdir().expect("tempdir");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db");
        supervised_fixture(&db, "s1").await;
        let fence = claimed_fence("s1", "run-1");
        assert!(db.claim_session_run(&fence).await.expect("claim"));

        db.execute_for_test(
            "CREATE TRIGGER abort_inbox BEFORE INSERT ON bot_inbox BEGIN SELECT RAISE(ABORT, 'inbox insert failed'); END;",
        )
        .await
        .expect("trigger");
        let report = BotSessionReport {
            pending_entry_id: None,
            ..report_keyed("run:run-1", BotSessionReportOutcome::Completed)
        };
        assert!(
            db.append_chat_messages_as_run_with_report(
                &fence,
                &[ChatMessage::assistant("answer", jiff::Timestamp::now())],
                Some(&report),
            )
            .await
            .is_err(),
            "the inbox insert failure fails the whole batch"
        );
        assert!(
            db.get_messages("s1").await.expect("rows").is_empty(),
            "no partial turn rows survive"
        );
        assert_eq!(marker_count(&db, "s1").await, 0, "no marker survives");
        db.execute_for_test("DROP TRIGGER abort_inbox;")
            .await
            .expect("drop trigger");
    }
}
