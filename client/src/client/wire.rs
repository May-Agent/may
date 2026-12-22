//! Agent events as the daemon streams them to the TUI.
//!
//! The wire carries aither's own serde-enabled [`TimedEvent`], so the TUI's
//! rendering code is the same whether the agent runs in-process or in the
//! daemon. What May adds beside aither's events are the other
//! [`SessionAgentBody`] variants.

use aither_agent::{AgentEvent, TimedEvent};
use serde::{Deserialize, Serialize};

/// How far a compaction of a session has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionPhase {
    /// A compaction began.
    Started,
    /// The compaction replaced the context with its handoff.
    Applied,
    /// There was no conversation to compact.
    NothingToCompact,
    /// The compaction failed; the failure is reported where it was asked
    /// for, and the context is as it was.
    Failed,
    /// A newer compaction superseded this one before it landed.
    Discarded,
}

impl CompactionPhase {
    /// The phase a compaction event reports, or `None` for any other event.
    #[must_use]
    pub const fn from_event(event: &AgentEvent) -> Option<Self> {
        use aither_agent::CompactionOutcome;
        Some(match event {
            AgentEvent::CompactionStarted { .. } => Self::Started,
            AgentEvent::CompactionEnded { outcome, .. } => match outcome {
                CompactionOutcome::Applied(_) => Self::Applied,
                CompactionOutcome::NothingToCompact => Self::NothingToCompact,
                CompactionOutcome::Failed(_) => Self::Failed,
                CompactionOutcome::Discarded => Self::Discarded,
                _ => return None,
            },
            _ => return None,
        })
    }
}

/// One frame of the `session_compaction` event kind. Compactions run
/// between turns as well as in them, so the frame belongs to no turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCompactionFrame {
    /// Session being compacted.
    pub session_id: String,
    /// Where the compaction stands.
    pub phase: CompactionPhase,
}

/// How a daemon run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunEnd {
    /// The turn completed.
    Completed,
    /// The turn paused for a browser takeover.
    Paused,
    /// The turn was stopped.
    Cancelled,
    /// The turn failed.
    Failed,
}

/// One frame of the `session_agent` event kind.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionAgentFrame {
    /// Session the run belongs to.
    pub session_id: String,
    /// Turn the frame belongs to.
    pub turn_id: String,
    /// When the daemon emitted the frame.
    pub at: jiff::Timestamp,
    /// What happened.
    pub body: SessionAgentBody,
}

/// One frame of the `session_suggestion` event kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuggestionFrame {
    /// The aux request that produced the update.
    #[serde(default)]
    pub request_id: u64,
    /// Session the suggestion belongs to.
    #[serde(default)]
    pub session_id: String,
    /// `ready` with `text`, or `cleared`.
    pub state: String,
    /// The suggested prompt when `state` is `ready`.
    #[serde(default)]
    pub text: Option<String>,
}

/// One frame of the `session_warning` event kind: something the user should
/// know about the session's work, shown in the message stream and never
/// part of the agent's context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WarningFrame {
    /// Session the warning belongs to.
    pub session_id: String,
    /// The warning text.
    pub message: String,
}

/// One frame of the `session_recap` event kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecapFrame {
    /// The aux request that produced the update.
    #[serde(default)]
    pub request_id: u64,
    /// Session the recap belongs to.
    #[serde(default)]
    pub session_id: String,
    /// `ready` with a card, or `error`.
    pub state: String,
    /// The catch-up summary when `state` is `ready`.
    #[serde(default)]
    pub summary: Option<String>,
    /// The suggested next step, when the recap named one.
    #[serde(default)]
    pub next_action: Option<String>,
}

/// What a parked run waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, skyzen::ToSchema)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum HoldReason {
    /// An upstream quota reset.
    Quota {
        /// When the run continues.
        #[schema(value_type = String)]
        until: jiff::Timestamp,
    },
    /// The backoff before a retry of a transient provider failure.
    Retry {
        /// When the run continues.
        #[schema(value_type = String)]
        until: jiff::Timestamp,
        /// Which retry on the provider this is.
        retry: u32,
    },
    /// The network is gone; the run continues once it is back.
    Network,
}

/// Real lifecycle stage of a turn before or between model responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStage {
    /// Initial turn preparation before a more specific stage is reported.
    Preparing,
    /// Checking the session's repository binding and trust.
    CheckingRepo,
    /// Loading the session transcript, profile, and context snapshot.
    LoadingContext,
    /// Ensuring the session's container runtime and workspace are running.
    StartingContainer,
    /// Building or synchronizing the agent and its tools.
    PreparingAgent,
    /// Waiting for the model API to begin streaming.
    WaitingForModel,
}

impl TurnStage {
    /// Human-readable label shown in live status lines.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Preparing => "Preparing",
            Self::CheckingRepo => "Checking repository",
            Self::LoadingContext => "Loading context",
            Self::StartingContainer => "Starting container",
            Self::PreparingAgent => "Preparing agent",
            Self::WaitingForModel => "Waiting for model",
        }
    }
}

/// What a `session_agent` frame reports.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionAgentBody {
    /// The turn entered a lifecycle stage.
    Stage {
        /// The active stage.
        stage: TurnStage,
    },
    /// A run started.
    Start {
        /// The user message the run answers, when it has one.
        #[serde(default)]
        content: Option<String>,
        /// Its row id in the session history, when the run stored it.
        #[serde(default)]
        message_id: Option<i32>,
    },
    /// An agent event of the run.
    Agent {
        /// The event, as aither emitted it.
        event: TimedEvent,
    },
    /// The model's context window as the daemon resolved it, sent with the
    /// usage of each request; clients show usage against it and look
    /// nothing up themselves.
    ContextWindow {
        /// The window, in tokens.
        tokens: u32,
    },
    /// The reply just streamed was not in the communication language: show
    /// this translation of it, marked as translated, and keep the original
    /// reachable.
    ReplyTranslated {
        /// The reply translated into the communication language.
        text: String,
        /// The communication language's ISO 639-3 code.
        language: String,
    },
    /// A reasoning phase of the run closed; `seconds` is how long the model
    /// spent on it, whether or not the provider returned readable text.
    ReasoningEnd {
        /// Seconds the phase lasted. Sub-second phases keep the fraction.
        seconds: f64,
    },
    /// The daemon read the script of the terminal call `call_id`; sent right
    /// after the call's start event, so a client renders the reading the
    /// daemon computed instead of parsing the script again.
    ToolReading {
        /// The call the reading belongs to.
        call_id: String,
        /// How the daemon read the script.
        reading: may_protocol::command_reading::CommandReading,
    },
    /// The card of the terminal call `call_id` changed: the call ran one of
    /// May's commands, and the card shows what it did. Sent whenever the
    /// card changes, and again after the run ended when the card did.
    ToolCard {
        /// The call the card belongs to.
        call_id: String,
        /// The card as it stands now; absent when the call has none, so the
        /// ordinary command row shows.
        #[serde(default)]
        card: Option<may_protocol::command_reading::Card>,
    },
    /// The call `call_id` ended in a refusal, not a failure — an unchanged
    /// re-read the policy rejected, so the task it read stays running. Sent
    /// right after the call's `ToolCallEnded`; a client renders the call as
    /// a notice instead of a failed tool call.
    ToolEnd {
        /// The call the refusal belongs to.
        call_id: String,
        /// Whether the call's result is a policy refusal.
        refused: bool,
    },
    /// The run is parked.
    Hold {
        /// What the run waits for.
        #[serde(flatten)]
        reason: HoldReason,
        /// The upstream message behind the wait.
        message: String,
    },
    /// The text the run streamed so far is discarded: its attempt failed and
    /// the prompt is resubmitted.
    Retract,
    /// The daemon withdrew the turn: it was stopped before any tool call or
    /// response text, so its message left the conversation, stored history
    /// and the agent's context. The client that sent it puts it back into
    /// its input; every client removes the message and the turn's markers.
    Withdrawn {
        /// The message text.
        content: String,
        /// The message's attachments.
        attachments: Vec<crate::daemon::types::ApiAttachment>,
    },
    /// The run ended.
    End {
        /// How it ended.
        outcome: RunEnd,
    },
}

/// One `session_runtime` event: the session's blocking-state snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRuntimeEvent {
    /// Session the snapshot belongs to.
    pub session_id: String,
    /// Its runtime summary.
    pub runtime: SessionRuntimeSnapshot,
}

/// One `session_index` event: coverage of the worktree index in repo-search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionIndexSnapshot {
    /// Session the coverage belongs to; empty when the subscriber named a
    /// cwd and no session is persisted yet.
    pub session_id: String,
    /// The worktree index's coverage; `None` when repo-search has not
    /// indexed it yet.
    pub index: Option<IndexCoverage>,
    /// Why coverage could not be read; set when repo-search is unreachable.
    /// Absent on a successful poll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One `session_issues` event: the issues the session's tasks link, as the
/// issue store reports them now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionIssuesFrame {
    /// Session the issues are linked from.
    pub session_id: String,
    /// One brief per linked issue.
    pub issues: Vec<may_protocol::issue_brief::IssueBrief>,
}

/// One `job.upserted` event: a job new to or changed in the session's
/// background snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobUpsertedFrame {
    /// Session the job belongs to.
    pub session_id: String,
    /// The job as it stands now.
    pub job: super::background::WireJob,
}

/// One `job.removed` event: a job gone from the session's background
/// snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobRemovedFrame {
    /// Session the job belonged to.
    pub session_id: String,
    /// The removed job's pid.
    pub pid: u32,
}

/// One `subagent.upserted` event: a subagent run new to or changed in the
/// session's background snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentUpsertedFrame {
    /// Session the run belongs to.
    pub session_id: String,
    /// The run as it stands now.
    pub subagent: super::background::WireSubagentRun,
}

/// One `subagent.removed` event: a subagent run gone from the session's
/// background snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentRemovedFrame {
    /// Session the run belonged to.
    pub session_id: String,
    /// The removed run's id.
    pub run_id: u64,
}

/// One `pipeline.upserted` event: a pipeline new to or changed in the
/// session's background snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipelineUpsertedFrame {
    /// Session the pipeline belongs to.
    pub session_id: String,
    /// The pipeline as it stands now.
    pub pipeline: super::background::WirePipeline,
}

/// One `pipeline.removed` event: a pipeline gone from the session's
/// background snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipelineRemovedFrame {
    /// Session the pipeline belonged to.
    pub session_id: String,
    /// The removed pipeline's launch id.
    pub launch_id: u64,
}

/// One `issue.upserted` event: a linked issue new to or changed in the
/// session's list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueUpsertedFrame {
    /// Session the issue is linked from.
    pub session_id: String,
    /// The issue as it stands now.
    pub issue: may_protocol::issue_brief::IssueBrief,
}

/// One `issue.removed` event: a linked issue gone from the session's list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueRemovedFrame {
    /// Session the issue was linked from.
    pub session_id: String,
    /// The removed issue's number.
    pub key: i64,
}

/// How much of a worktree index carries a vector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexCoverage {
    /// The index's phase.
    pub phase: repo_search_client::protocol::WirePhase,
    /// Chunks with a vector.
    pub with_vector: u64,
    /// Chunks in total.
    pub total: u64,
}

/// The session's blocking state, as `GET /api/sessions/{id}/runtime` and the
/// `session_runtime` event report it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRuntimeSnapshot {
    /// Top-level runtime state.
    pub state: may_protocol::session_runtime::SessionRuntimeState,
    /// Plan-mode state.
    pub plan_state: may_protocol::session_plan::SessionPlanState,
    /// Execution mode for the session, orthogonal to `plan_state`.
    #[serde(default)]
    pub execution_mode: may_protocol::execution_mode::ExecutionMode,
    /// Fusion pair member actively running, when one is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fusion_active_agent: Option<may_protocol::execution_mode::FusionAgent>,
    /// Yolo switch: every approval request is granted at once.
    #[serde(default)]
    pub yolo: bool,
    /// Experimental Truman mode state, when active for this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truman: Option<may_protocol::truman::TrumanModeState>,
    /// Memory switch: once off, the session neither reads nor contributes memories.
    #[serde(default)]
    pub memory_off: bool,
    /// Interactive-resource sub-state (browser, terminal).
    pub interactions: SessionInteractionSnapshot,
    /// Messages waiting to be processed.
    pub queued_count: usize,
    /// A message that must be dispatched before queued work.
    #[serde(default)]
    pub pending_immediate: Option<may_protocol::session_runtime::PendingUserMessage>,
    /// Messages queued for later dispatch.
    #[serde(default)]
    pub queued_messages: Vec<may_protocol::session_runtime::PendingUserMessage>,
    /// Permission request blocking the session, if any.
    #[serde(default)]
    pub waiting_permission: Option<PermissionPollItem>,
    /// Workspace request blocking the session, if any.
    #[serde(default)]
    pub waiting_workspace: Option<WorkspacePollItem>,
    /// Ask-user request blocking the session, if any.
    #[serde(default)]
    pub waiting_ask_user: Option<may_protocol::session_runtime::PersistedAskUserRequest>,
    /// Questions the agent asked that are neither answered nor withdrawn,
    /// oldest first.
    #[serde(default)]
    pub open_questions: Vec<may_protocol::session_runtime::PersistedAskUserRequest>,
}

impl Default for SessionRuntimeSnapshot {
    fn default() -> Self {
        Self {
            state: may_protocol::session_runtime::SessionRuntimeState::Idle,
            plan_state: may_protocol::session_plan::SessionPlanState::Disabled,
            execution_mode: may_protocol::execution_mode::ExecutionMode::Standard,
            fusion_active_agent: None,
            yolo: false,
            truman: None,
            memory_off: false,
            interactions: SessionInteractionSnapshot::default(),
            queued_count: 0,
            pending_immediate: None,
            queued_messages: Vec::new(),
            waiting_permission: None,
            waiting_workspace: None,
            waiting_ask_user: None,
            open_questions: Vec::new(),
        }
    }
}

/// Interactive-resource sub-state of a session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInteractionSnapshot {
    /// Browser interaction sub-state.
    #[serde(default)]
    pub browser: BrowserInteractionSnapshot,
    /// Terminal runtime sub-state.
    #[serde(default)]
    pub terminal: TerminalInteractionSnapshot,
}

/// Whether the browser is under user control.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserInteractionSnapshot {
    /// The user holds the browser while the agent waits.
    #[serde(default)]
    pub takeover_active: bool,
}

/// The session's terminal, as the daemon reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalInteractionSnapshot {
    /// Task currently attached, if any.
    #[serde(default)]
    pub task_id: Option<String>,
    /// Terminal output file, if any.
    #[serde(default)]
    pub output_file: Option<String>,
    /// Preview of its recent output, if any.
    #[serde(default)]
    pub output_preview: Option<String>,
    /// Notice to show the user about pending input, if any.
    #[serde(default)]
    pub input_notice: Option<String>,
}

/// A permission request blocking a session, as polls report it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionPollItem {
    /// Request id, the one `respond` answers.
    pub id: String,
    /// The request.
    #[serde(flatten)]
    pub request: may_protocol::session_runtime::PersistedPermissionRequestPayload,
}

/// A workspace request blocking a session, as polls report it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspacePollItem {
    /// Request id, the one `respond` answers.
    pub id: String,
    /// Path access is requested for.
    pub path: String,
    /// Why it is needed.
    pub reason: String,
    /// Session that asked, when it is not the connected one.
    #[serde(default)]
    pub session_id: Option<String>,
}

/// `POST /api/session-names` response body.
#[derive(Debug, Clone, Deserialize)]
pub struct IssuedSessionName {
    /// A session name no session was ever named by.
    pub name: String,
}

/// `POST /api/sessions` request body.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSessionRequest {
    /// Session name the daemon issued to this client through
    /// `/api/session-names`; the daemon issues one otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Model to bind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Profile to create it under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    /// Host directory the session works in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Repository to bind: `owner/repo`, a local path, or none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// The cloud machine the session runs entirely on; none for this
    /// machine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud: Option<crate::daemon::types::CloudSessionRequest>,
    /// Execution mode override; absent uses `[experimental] execution_mode`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_mode: Option<may_protocol::execution_mode::ExecutionMode>,
}

/// `PUT /api/sessions/{id}` request body.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSessionRequest {
    /// New title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// New model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Reasoning-effort override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Host directory the session works in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Repository to bind: `owner/repo`, a local path, or none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// One-shot/non-interactive flag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub non_interactive: Option<bool>,
    /// Turn memory off for the rest of the session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_off: Option<bool>,
    /// New execution mode for the session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_mode: Option<may_protocol::execution_mode::ExecutionMode>,
}

/// `POST /api/sessions/{id}/rewind` request body.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RewindRequest {
    /// Transcript entry id of the user message where the cut starts.
    pub entry_id: String,
}

/// `GET /api/sessions/{id}/transcript` response: a page of folded
/// transcript entries; `hasMore`/`cursor` are unused by the TUI today.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireTranscriptPage {
    /// Entries, oldest first.
    pub entries: Vec<WireTranscriptEntry>,
}

/// One transcript entry; `kind` tags the variant.
#[derive(Debug, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum WireTranscriptEntry {
    /// User prompt.
    User {
        /// Stored row id of the entry's first row, as a decimal string.
        id: String,
        /// RFC3339 timestamp.
        timestamp: Option<String>,
        /// Prompt text.
        text: String,
        /// Attachments, as the daemon records them.
        attachments: Vec<may_protocol::session_runtime::PersistedAttachment>,
    },
    /// Assistant reply.
    Assistant {
        /// Stored row id.
        id: String,
        /// RFC3339 timestamp.
        timestamp: Option<String>,
        /// Reply text.
        text: String,
        /// Thinking transcript, when present.
        thinking: Option<String>,
        /// Display translation, when present.
        translation: Option<crate::session::history::MessageTranslation>,
        /// Token stats, when present.
        stats: Option<may_protocol::session_messages::ChatMessageStats>,
    },
    /// Tool call, merged from its start and end rows.
    ToolCall {
        /// Stored row id of the call's start record.
        id: String,
        /// RFC3339 timestamp.
        timestamp: Option<String>,
        /// Tool call id.
        call_id: String,
        /// Tool name.
        name: String,
        /// Raw JSON arguments.
        arguments: String,
        /// `running`, `done` or `stopped`.
        status: String,
        /// Stored result, when finished.
        result: Option<aither_core::llm::ToolResult>,
        /// How the daemon read a terminal call's script.
        #[serde(default)]
        reading: Option<may_protocol::command_reading::CommandReading>,
        /// The call's card, when it ran one of May's commands that renders
        /// as one.
        #[serde(default)]
        card: Option<may_protocol::command_reading::Card>,
    },
    /// An agent question or permission/workspace request.
    InteractionRequest {
        /// Stored row id.
        id: String,
        /// RFC3339 timestamp.
        timestamp: Option<String>,
        /// `askUser`, `permission` or `workspace`.
        interaction: String,
        /// Stored content.
        content: String,
    },
    /// The user's answer to an interaction request.
    InteractionResponse {
        /// Stored row id.
        id: String,
        /// RFC3339 timestamp.
        timestamp: Option<String>,
        /// `askUser`, `permission` or `workspace`.
        interaction: String,
        /// Stored content.
        content: String,
    },
    /// Why a turn ended, as its stored record.
    TurnEnd {
        /// Stored row id.
        id: String,
        /// RFC3339 timestamp.
        timestamp: Option<String>,
        /// Stored content: the serialized turn end record.
        content: String,
    },
    /// Hidden per-turn context.
    HiddenContext {
        /// Stored row id.
        id: String,
        /// RFC3339 timestamp.
        timestamp: Option<String>,
        /// Stored content.
        text: String,
    },
    /// Daemon-generated catch-up summary.
    Recap {
        /// Stored row id.
        id: String,
        /// RFC3339 timestamp.
        timestamp: Option<String>,
        /// Stored content.
        content: String,
    },
    /// System row.
    System {
        /// Stored row id.
        id: String,
        /// RFC3339 timestamp.
        timestamp: Option<String>,
        /// Stored content.
        text: String,
    },
}

/// One `GET /api/sessions/{id}` response, the fields a client session needs.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireSession {
    /// Session id.
    pub id: String,
    /// Title.
    pub title: String,
    /// Last-modified timestamp, RFC 3339.
    pub last_modified: String,
    /// Profile the session belongs to.
    pub profile_id: Option<String>,
    /// Model bound to the session.
    pub model: String,
    /// Reasoning effort override, if any.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Repository binding, if any.
    #[serde(default)]
    pub repo: Option<String>,
    /// `?after=` cursor for `/api/sessions/{id}/events`; present on
    /// `GET /api/sessions/{id}` only.
    #[serde(default)]
    pub cursor: Option<String>,
    /// The cloud machine the session lives on; none for the daemon's own.
    #[serde(default)]
    pub location: Option<crate::daemon::types::SessionLocation>,
}

/// One `pr_events` entry over the wire, mirroring `ApiPrEvent`.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePrEvent {
    /// Session identifier that recorded this event.
    #[serde(default)]
    pub session_id: String,
    /// Actor (`"main"`, subagent name, or `"user"`) that performed the event.
    #[serde(default)]
    pub actor: String,
    /// Last message ID in the session when the event was recorded.
    #[serde(default)]
    pub message_id: Option<i64>,
    /// Event kind (for example `"opened"`, `"rejected"`, `"merged"`, `"closed"`).
    pub kind: String,
    /// Optional human-readable event detail such as rejection or failure output.
    #[serde(default)]
    pub detail: Option<String>,
    /// UTC timestamp when the event was recorded.
    pub created_at: String,
}

/// One session PR over the wire, mirroring the daemon's `ApiPr`.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePr {
    /// Global database row id (for `POST /api/prs/{id}/merge` and `/close`).
    #[serde(default)]
    pub id: i64,
    /// Repository identity key.
    #[serde(default)]
    pub repo_key: String,
    /// Owning session id.
    #[serde(default)]
    pub session_id: String,
    /// Whether the owning session was deleted.
    #[serde(default)]
    pub orphaned: bool,
    /// Whether repository policy requires user review before landing.
    #[serde(default)]
    pub require_review: bool,
    /// Per-repository PR number.
    pub number: i64,
    /// PR title.
    pub title: String,
    /// Lifecycle state.
    pub state: may_db::PrState,
    /// `may`, `github` or `gitlab`.
    pub backend: String,
    /// Associated issue number, when linked.
    #[serde(default)]
    pub issue_number: Option<i64>,
    /// Whether the PR merges itself once checks pass.
    #[serde(default)]
    pub auto_merge: bool,
    /// Base commit SHA.
    #[serde(default)]
    pub base_sha: String,
    /// Pinned head commit SHA, if any.
    #[serde(default)]
    pub head_sha: Option<String>,
    /// Merge commit SHA, when merged locally.
    #[serde(default)]
    pub merge_commit_sha: Option<String>,
    /// Live check rollup of the PR's head, when the daemon read one.
    #[serde(default)]
    pub checks: Option<WirePrChecks>,
    /// Why the daemon's last read of the checks failed, when it did.
    #[serde(default)]
    pub checks_error: Option<String>,
    /// Transition events, oldest first.
    #[serde(default)]
    pub events: Vec<WirePrEvent>,
    /// Latest update timestamp.
    pub updated_at: String,
}

/// The PR list the daemon pushes as `prs.changed` when a PR or its checks
/// change.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrsChangedFrame {
    /// Session the PRs belong to.
    pub session_id: String,
    /// The session's PRs as they stand now.
    pub prs: Vec<WirePr>,
}

/// How many of a PR's checks sit in each state — the rollup GitHub shows —
/// and each check.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePrChecks {
    /// Still running or not yet reported.
    pub pending: u32,
    /// Concluded successfully.
    pub passed: u32,
    /// Failed, timed out, cancelled or errored.
    pub failed: u32,
    /// Each check, in GitHub's order.
    #[serde(default)]
    pub items: Vec<WirePrCheck>,
}

impl WirePrChecks {
    /// Checks that concluded, passed or failed.
    #[must_use]
    pub const fn finished(&self) -> u32 {
        self.passed + self.failed
    }

    /// Every check.
    #[must_use]
    pub const fn total(&self) -> u32 {
        self.passed + self.failed + self.pending
    }
}

/// One check of a PR's head commit.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePrCheck {
    /// Check run or status context name.
    pub name: String,
    /// `queued`, `running`, `passed` or `failed`.
    pub state: String,
    /// When it started; absent while queued.
    #[serde(default)]
    pub started_at: Option<jiff::Timestamp>,
    /// When it concluded.
    #[serde(default)]
    pub finished_at: Option<jiff::Timestamp>,
    /// Where GitHub shows the check, with its detail and log.
    #[serde(default)]
    pub url: Option<String>,
}

impl WirePrCheck {
    /// Seconds the check has run (while running) or took (concluded) as of
    /// `now`.
    #[must_use]
    pub fn duration_secs(&self, now: jiff::Timestamp) -> Option<u64> {
        let started = self.started_at?;
        let end = self.finished_at.unwrap_or(now);
        u64::try_from(end.duration_since(started).as_secs()).ok()
    }
}

#[cfg(test)]
mod tests {
    use aither_agent::{AgentError, AgentEvent, AgentPath, RunOutcome, TimedEvent};
    use aither_core::llm::{ToolCallId, ToolResult};

    use super::SessionAgentBody;

    fn round_trip(body: &SessionAgentBody) -> SessionAgentBody {
        let json = serde_json::to_string(body).expect("serialize");
        serde_json::from_str(&json).expect("deserialize")
    }

    #[test]
    fn tool_results_survive_the_round_trip() {
        let body = SessionAgentBody::Agent {
            event: TimedEvent::now(
                AgentPath::main(),
                AgentEvent::tool_call_ended(ToolCallId::new("t1"), ToolResult::text("done")),
            ),
        };
        let SessionAgentBody::Agent { event } = round_trip(&body) else {
            panic!("an agent frame comes back as one");
        };
        assert!(event.agent.is_main());
        assert!(matches!(
            event.event,
            AgentEvent::ToolCallEnded { ref call, ref result, .. }
                if call.as_str() == "t1" && *result == ToolResult::text("done")
        ));
    }

    #[test]
    fn a_context_window_frame_survives_the_round_trip() {
        assert!(matches!(
            round_trip(&SessionAgentBody::ContextWindow { tokens: 262_144 }),
            SessionAgentBody::ContextWindow { tokens: 262_144 }
        ));
    }

    #[test]
    fn a_tool_reading_frame_survives_the_round_trip() {
        use super::SessionAgentBody;
        let body = SessionAgentBody::ToolReading {
            call_id: "t1".to_string(),
            reading: may_protocol::command_reading::CommandReading::of("cat a.rs"),
        };
        let json = serde_json::to_string(&body).expect("serialize");
        assert!(
            json.contains("\"toolReading\"") || json.contains("tool_reading"),
            "{json}"
        );
        let back: SessionAgentBody = serde_json::from_str(&json).expect("deserialize");
        assert!(matches!(
            back,
            SessionAgentBody::ToolReading { ref call_id, ref reading }
                if call_id == "t1" && reading.summary().is_some()
        ));
    }

    #[test]
    fn a_tool_card_frame_survives_the_round_trip_and_withdraws_with_no_card() {
        use super::SessionAgentBody;
        use may_protocol::command_reading::Card;
        let card = Card::AskUser {
            request_id: "r1".to_string(),
            questions: Vec::new(),
            answers: None,
        };
        for card in [Some(card), None] {
            let body = SessionAgentBody::ToolCard {
                call_id: "t1".to_string(),
                card: card.clone(),
            };
            let json = serde_json::to_string(&body).expect("serialize");
            let back: SessionAgentBody = serde_json::from_str(&json).expect("deserialize");
            assert!(matches!(
                back,
                SessionAgentBody::ToolCard { call_id, card: back } if call_id == "t1" && back == card
            ));
        }
    }

    #[test]
    fn a_reply_translation_survives_the_round_trip() {
        let body = SessionAgentBody::ReplyTranslated {
            text: "全部完成。".to_string(),
            language: "cmn".to_string(),
        };
        let json = serde_json::to_string(&body).expect("serialize");
        assert!(json.contains("\"reply_translated\""), "{json}");
        assert!(matches!(
            round_trip(&body),
            SessionAgentBody::ReplyTranslated { ref text, ref language }
                if text == "全部完成。" && language == "cmn"
        ));
    }

    /// An agent event of the kind only aither emits, built from its serde
    /// form.
    fn emitted(event: &serde_json::Value) -> TimedEvent {
        let timed = serde_json::json!({
            "at": "2026-01-01T00:00:00Z",
            "agent": [],
            "event": event,
        });
        serde_json::from_value(timed).expect("a timed event")
    }

    #[test]
    fn compaction_recovery_survives_the_round_trip() {
        let error = AgentError::Llm {
            message: "too long".to_string(),
            failure: aither_core::llm::Failure::transient(),
        };
        let body = SessionAgentBody::Agent {
            event: emitted(&serde_json::json!({
                "CompactionRecovery": {
                    "error": serde_json::to_value(&error).expect("error"),
                    "alerts_removed": 2,
                    "outputs_spilled": 3,
                },
            })),
        };
        let SessionAgentBody::Agent { event } = round_trip(&body) else {
            panic!("an agent frame comes back as one");
        };
        assert!(matches!(
            event.event,
            AgentEvent::CompactionRecovery {
                error: AgentError::Llm { ref message, .. },
                alerts_removed: 2,
                outputs_spilled: 3,
                ..
            } if message == "too long"
        ));
    }

    #[test]
    fn a_failed_run_comes_back_with_its_error() {
        let failure = aither_core::llm::Failure::transient()
            .with_retry_after(Some(std::time::Duration::from_secs(5)));
        let error = AgentError::Llm {
            message: "overloaded".to_string(),
            failure,
        };
        let body = SessionAgentBody::Agent {
            event: emitted(&serde_json::json!({
                "RunEnded": {
                    "run": "r1",
                    "outcome": { "Failed": { "error": serde_json::to_value(&error).expect("error") } },
                },
            })),
        };
        let SessionAgentBody::Agent { event } = round_trip(&body) else {
            panic!("an agent frame comes back as one");
        };
        assert!(matches!(
            event.event,
            AgentEvent::RunEnded {
                outcome: RunOutcome::Failed {
                    error: AgentError::Llm { ref message, failure: back },
                },
                ..
            } if message == "overloaded" && back == failure
        ));
    }
}
