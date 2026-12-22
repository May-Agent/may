//! State types for TUI modes and config editing.

use may_client::session::import::ForeignSessionSummary;
use may_config::config::MayConfig;
use may_config::config::ProviderType;
use may_harness::harness::ask_user::{AskUserRequest, Question};
use may_harness::workspace_request::WorkspaceRequest;
use may_protocol::session_runtime::PersistedSecretRequest;

/// Which sessions the session popup lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionView {
    /// Pinned, running and recently used sessions (`/session`).
    #[default]
    Recent,
    /// Archived sessions (`/archive`); opening one makes it recent again.
    Archive,
}

/// Application mode.
#[derive(Debug)]
pub enum AppMode {
    /// Main chat mode - typing and viewing
    Chat,
    /// Session selection popup
    SessionSelect,
    /// File picker popup
    FilePicker,
    /// Help screen
    Help,
    /// Full-screen tool detail view
    ToolDetail,
    /// Unified configuration screen with sections (Providers, Models, Preferences)
    Config,
    /// Quick model selector popup (anchored near input)
    ModelSelect,
    /// Reasoning-effort selector popup (`/effort`)
    EffortSelect,
    /// Model picker for tier configuration in Config screen
    TierModelPicker,
    /// GitHub Copilot OAuth authentication
    CopilotAuth,
    /// `ChatGPT` subscription OAuth authentication
    ChatgptAuth,
    /// `/login` provider picker
    Login,
    /// A forge host's login, from `/login`.
    ForgeAuth,
    /// `/connect` picker for ACP agents
    Connect(super::connect::ConnectState),
    /// xAI Grok OAuth authentication
    GrokAuth,
    /// `OpenRouter` OAuth authentication
    OpenrouterAuth,
    /// Quotio local helper and `CLIProxyAPI` connection
    QuotioAuth,
    /// Permission approval dialog for elevated terminal modes.
    PermissionConfirm(PermissionConfirmState),
    /// Workspace access confirmation dialog
    WorkspaceConfirm(WorkspaceConfirmState),
    /// Startup prompt offering read/write access to the launch directory
    LaunchGrant(LaunchGrantState),
    /// Startup prompt deciding the launch repository's trust level
    RepoTrust(RepoTrustState),
    /// MCP server management overlay
    McpManage,
    /// SSH server management overlay
    SshManage,
    /// The profile's cloud machine setup (`/cloud`)
    CloudManage,
    /// Ask user dialog
    AskUser(AskUserState),
    /// Skill management popup
    SkillManage,
    /// Profile switcher popup
    ProfileSelect,
    /// Rewind picker: restore the conversation (and optionally the code)
    /// to the point before a user prompt
    Rewind(RewindState),
    /// `/resume-claude` picker over Claude Code transcripts
    ResumePicker(ResumePickerState),
    /// Background jobs and running subagents viewer
    Jobs,
    /// Detail view of one background job or subagent run
    JobDetail(JobDetailState),
    /// `/bot` resident May Bot management, chat, trace, approvals, and memory viewer
    Bots(BotsState),
    /// `/btw` side-question overlay: answered outside conversation history
    Btw(BtwState),
    /// `/progress` overlay: the remaining work with a progress bar
    Progress(ProgressState),
    /// Zoomed image overlay (click an inline image to open)
    ImageView(ImageViewState),
    /// Quit confirmation shown while the session's agent still runs
    QuitConfirm(QuitConfirmState),
}

/// State for the zoomed image overlay.
#[derive(Debug, Clone)]
pub struct ImageViewState {
    /// Key of the decoded image in `App::image_cache`.
    pub key: String,
    /// Path or URL shown under the image.
    pub caption: String,
}

impl AppMode {
    /// Stable name of the current mode for diagnostics.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::SessionSelect => "session-select",
            Self::FilePicker => "file-picker",
            Self::Help => "help",
            Self::ToolDetail => "tool-detail",
            Self::Config => "config",
            Self::ModelSelect => "model-select",
            Self::EffortSelect => "effort-select",
            Self::TierModelPicker => "tier-model-picker",
            Self::CopilotAuth => "copilot-auth",
            Self::ChatgptAuth => "chatgpt-auth",
            Self::Login => "login",
            Self::ForgeAuth => "forge_auth",
            Self::Connect(_) => "connect",
            Self::GrokAuth => "grok-auth",
            Self::OpenrouterAuth => "openrouter-auth",
            Self::QuotioAuth => "quotio-auth",
            Self::PermissionConfirm(_) => "permission-confirm",
            Self::WorkspaceConfirm(_) => "workspace-confirm",
            Self::LaunchGrant(_) => "launch-grant",
            Self::RepoTrust(_) => "repo-trust",
            Self::McpManage => "mcp-manage",
            Self::SshManage => "ssh-manage",
            Self::CloudManage => "cloud-manage",
            Self::AskUser(_) => "ask-user",
            Self::SkillManage => "skill-manage",
            Self::ProfileSelect => "profile-select",
            Self::Rewind(_) => "rewind",
            Self::ResumePicker(_) => "resume-picker",
            Self::Jobs => "jobs",
            Self::JobDetail(_) => "job-detail",
            Self::Bots(_) => "bots",
            Self::Btw(_) => "btw",
            Self::Progress(_) => "progress",
            Self::ImageView(_) => "image-view",
            Self::QuitConfirm(_) => "quit-confirm",
        }
    }
}

/// State of the quit confirmation: the screen the user was on when they
/// asked to quit, restored when they cancel it.
#[derive(Debug)]
pub struct QuitConfirmState {
    /// Mode to go back to when the quit is cancelled.
    pub return_to: Box<AppMode>,
}

/// Active tab inside the `/bot` overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BotsTab {
    /// User-visible conversation with the selected bot.
    #[default]
    Chat,
    /// Internal activity trace (plain text & tool events).
    Trace,
    /// Permission approvals (including escalated cards with bot notes).
    Approvals,
    /// Hierarchical memory tree & `memory.git` commit history.
    Memory,
}

impl BotsTab {
    /// Cycles to the next tab.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Chat => Self::Trace,
            Self::Trace => Self::Approvals,
            Self::Approvals => Self::Memory,
            Self::Memory => Self::Chat,
        }
    }

    /// Display label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Chat => "Chat",
            Self::Trace => "Trace",
            Self::Approvals => "Approvals",
            Self::Memory => "Memory",
        }
    }
}

/// State of the `/bot` overlay.
#[derive(Debug, Clone, Default)]
pub struct BotsState {
    /// Loaded resident bots.
    pub bots: Vec<may_protocol::bot::BotSummary>,
    /// Selected index into `bots`.
    pub selected: usize,
    /// Active detail tab.
    pub tab: BotsTab,
    /// Messages for the selected bot.
    pub messages: Vec<may_protocol::bot::BotChatMessage>,
    /// Internal run trace entries for the selected bot.
    pub trace: Vec<may_protocol::bot::BotTraceEntry>,
    /// Approval requests for the selected bot.
    pub approvals: Vec<may_protocol::bot::BotApprovalItem>,
    /// Selected approval index on the Approvals tab.
    pub approval_selected: usize,
    /// Memory tree root for the selected bot.
    pub memory_tree: Option<may_protocol::bot::BotMemoryNode>,
    /// `memory.git` commit history for the selected bot.
    pub memory_commits: Vec<may_protocol::bot::BotMemoryCommit>,
    /// Message composer input on the Chat tab (or new bot name when `creating_bot` is true).
    pub input: String,
    /// Whether the user is typing a new bot name (`n`).
    pub creating_bot: bool,
    /// Whether the user is typing a chat message (`i`).
    pub composing: bool,
    /// Loading indicator.
    pub loading: bool,
    /// Error or status banner inside the overlay.
    pub notice: Option<String>,
}

impl BotsState {
    /// Currently selected bot, if any.
    #[must_use]
    pub fn current(&self) -> Option<&may_protocol::bot::BotSummary> {
        self.bots.get(self.selected)
    }
}

/// `/btw` overlay state: type a question, stream a one-off answer.
#[derive(Debug, Clone, Default)]
pub struct BtwState {
    /// Question text being typed, then the submitted question.
    pub input: String,
    /// Answer streamed back so far.
    pub answer: String,
    /// A request is in flight.
    pub loading: bool,
    /// The request finished (answer complete) or failed.
    pub done: bool,
    /// Failure text when the request failed.
    pub error: Option<String>,
    /// Scroll offset (lines) for long answers.
    pub scroll: u16,
}

/// `/progress` overlay state: one request, then the report it returns.
#[derive(Debug, Clone, Default)]
pub struct ProgressState {
    /// The request is in flight.
    pub loading: bool,
    /// The report once it arrived.
    pub report: Option<may_protocol::progress::ProgressReport>,
    /// Failure text when the request failed.
    pub error: Option<String>,
    /// Scroll offset (lines) for a long report.
    pub scroll: u16,
}

/// What the job-detail view is showing.
#[derive(Debug, Clone, Copy)]
pub enum JobDetailTarget {
    /// A background terminal job — output is fetched live by pid.
    Job(u32),
    /// A tracked `subagent` run — stats refresh from the tracker.
    Subagent(u64),
}

/// State for the job/subagent detail view.
#[derive(Debug)]
pub struct JobDetailState {
    /// Which entry the view follows.
    pub target: JobDetailTarget,
    /// Latest job info for a `Job` target; `None` once the pid is gone.
    pub job: Option<aither_sandbox::JobInfo>,
    /// Latest buffered output for a `Job` target.
    pub output: Option<Vec<u8>>,
    /// Latest snapshot for a `Subagent` target; kept after the run ends.
    pub subagent: Option<may_client::subagent_tracker::SubagentRunSnapshot>,
    /// Whether the followed entry has finished.
    pub finished: bool,
    /// Scroll offset into the rendered body.
    pub scroll: usize,
    /// Last time the view refreshed its data.
    pub refreshed: Option<std::time::Instant>,
}

impl JobDetailState {
    /// Empty detail state for `target`.
    #[must_use]
    pub const fn new(target: JobDetailTarget) -> Self {
        Self {
            target,
            job: None,
            output: None,
            subagent: None,
            finished: false,
            scroll: 0,
            refreshed: None,
        }
    }
}

/// One rewindable prompt: a user message plus the code changes the turn
/// it started is known to have made.
#[derive(Debug, Clone)]
pub struct RewindPrompt {
    /// Position of the persisted user message in session history; the
    /// rewind cut point.
    pub history_index: usize,
    /// Full prompt text (restored into the input box on rewind).
    pub content: String,
    /// Attachments carried by the prompt (restored with the text).
    pub attachments: Vec<crate::queue::Attachment>,
    /// Files changed by the turn this prompt started (all roots), when
    /// the turn's tool calls are still in the stream.
    pub files: usize,
    /// Total added lines.
    pub additions: usize,
    /// Total deleted lines.
    pub deletions: usize,
}

/// Searchable Claude Code session picker opened by `/resume-claude`.
#[derive(Debug)]
pub struct ResumePickerState {
    /// Transcripts, newest mtime first.
    pub sessions: Vec<ForeignSessionSummary>,
    /// Cursor in the filtered list.
    pub selected: usize,
    /// Filter over title, cwd, and id.
    pub search: String,
    /// Listing is still running off the event loop.
    pub loading: bool,
}

impl ResumePickerState {
    /// Empty picker shown while transcripts are listed.
    #[must_use]
    pub const fn loading() -> Self {
        Self {
            sessions: Vec::new(),
            selected: 0,
            search: String::new(),
            loading: true,
        }
    }

    /// Indices into `sessions` matching `search` (title, cwd, id).
    #[must_use]
    pub fn filtered(&self) -> Vec<usize> {
        if self.search.is_empty() {
            return (0..self.sessions.len()).collect();
        }
        let query = self.search.to_lowercase();
        self.sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| {
                session.title.to_lowercase().contains(&query)
                    || session.id.to_lowercase().contains(&query)
                    || session
                        .cwd
                        .as_ref()
                        .is_some_and(|cwd| cwd.to_lowercase().contains(&query))
            })
            .map(|(index, _)| index)
            .collect()
    }
}

/// Rewind picker state: first pick a prompt, then the restoration scope.
#[derive(Debug)]
pub struct RewindState {
    /// User prompts, oldest first.
    pub targets: Vec<RewindPrompt>,
    /// Cursor position; `targets.len()` is the trailing `(current)` entry,
    /// which selects nothing and simply closes the picker.
    pub selected: usize,
}

/// Per-question interaction state.
pub struct AskUserQuestionState {
    /// Cursor position in the option list (includes the extra custom item).
    pub cursor: usize,
    /// Selected option indices (for the predefined options).
    pub selections: Vec<usize>,
    /// Whether the user is typing a custom answer.
    pub custom_mode: bool,
    /// Custom answer text buffer; the secret value of a secret question.
    pub custom_text: String,
    /// The user declined to give the secret this question asks for.
    pub declined: bool,
}

impl std::fmt::Debug for AskUserQuestionState {
    /// Without the text buffer, which may hold a secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AskUserQuestionState")
            .field("cursor", &self.cursor)
            .field("selections", &self.selections)
            .field("custom_mode", &self.custom_mode)
            .field("declined", &self.declined)
            .finish_non_exhaustive()
    }
}

impl Default for AskUserQuestionState {
    fn default() -> Self {
        Self::new()
    }
}

impl AskUserQuestionState {
    /// Whether the user chose an option, wrote a text or declined a secret.
    /// Nothing else answers a question.
    #[must_use]
    pub fn is_answered(&self) -> bool {
        self.declined || !self.selections.is_empty() || !self.custom_text.trim().is_empty()
    }

    /// Create empty question state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            cursor: 0,
            selections: Vec::new(),
            custom_mode: false,
            custom_text: String::new(),
            declined: false,
        }
    }
}

/// State for the `ask_user` interaction.
impl std::fmt::Debug for AskUserState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AskUserState")
            .field("question_count", &self.questions.len())
            .field("current_question", &self.current_question)
            .finish_non_exhaustive()
    }
}

/// Live `ask_user` interaction state (request id, question states, focus).
pub struct AskUserState {
    /// Stable persisted request identifier.
    pub request_id: String,
    /// The prompt a run is blocked on (holds the response channel); `None`
    /// for daemon-held prompts and open questions.
    pub request: Option<AskUserRequest>,
    /// Whether a run is blocked waiting on this prompt (`true` for both
    /// in-process oneshot prompts and daemon-held `waiting_ask_user` prompts;
    /// `false` for non-blocking open questions).
    pub blocking: bool,
    /// Normalized list of questions.
    pub questions: Vec<Question>,
    /// The secret each question collects, parallel to `questions`.
    pub secrets: Vec<Option<PersistedSecretRequest>>,
    /// Current question index.
    pub current_question: usize,
    /// Per-question state.
    pub question_states: Vec<AskUserQuestionState>,
}

impl AskUserState {
    /// Build interaction state for `request` and its `questions`.
    #[must_use]
    pub fn new(request_id: String, request: AskUserRequest, questions: Vec<Question>) -> Self {
        let secrets = questions.iter().map(|_| None).collect();
        Self::build(request_id, Some(request), true, questions, secrets)
    }

    /// Build interaction state for a daemon-held blocking prompt.
    #[must_use]
    pub fn for_blocking_prompt(
        prompt: may_protocol::session_runtime::PersistedAskUserRequest,
    ) -> Self {
        Self::from_persisted(prompt, true)
    }

    /// Build interaction state for the open question `open`.
    #[must_use]
    pub fn for_open_question(open: may_protocol::session_runtime::PersistedAskUserRequest) -> Self {
        Self::from_persisted(open, false)
    }

    fn from_persisted(
        prompt: may_protocol::session_runtime::PersistedAskUserRequest,
        blocking: bool,
    ) -> Self {
        let (questions, secrets) = prompt
            .questions
            .into_iter()
            .map(|question| {
                (
                    Question {
                        section: question.section,
                        question: question.question,
                        option: question.option,
                        multi_select: question.multi_select,
                    },
                    question.secret,
                )
            })
            .unzip();
        Self::build(prompt.id, None, blocking, questions, secrets)
    }

    fn build(
        request_id: String,
        request: Option<AskUserRequest>,
        blocking: bool,
        questions: Vec<Question>,
        secrets: Vec<Option<PersistedSecretRequest>>,
    ) -> Self {
        let states = questions
            .iter()
            .map(|_| AskUserQuestionState::new())
            .collect();
        Self {
            request_id,
            request,
            blocking,
            questions,
            secrets,
            current_question: 0,
            question_states: states,
        }
    }

    /// Current question being displayed.
    #[must_use]
    pub fn current(&self) -> Option<&Question> {
        self.questions.get(self.current_question)
    }

    /// Current question's mutable state.
    pub fn current_state_mut(&mut self) -> Option<&mut AskUserQuestionState> {
        self.question_states.get_mut(self.current_question)
    }

    /// Current question's state.
    #[must_use]
    pub fn current_state(&self) -> Option<&AskUserQuestionState> {
        self.question_states.get(self.current_question)
    }

    /// Total number of items in the list for current question:
    /// options + "Custom answer"
    #[must_use]
    pub fn current_item_count(&self) -> usize {
        self.current().map_or(0, |q| q.option.len() + 1)
    }

    /// The secret the current question collects, if it asks for one.
    #[must_use]
    pub fn current_secret(&self) -> Option<&PersistedSecretRequest> {
        self.secrets.get(self.current_question)?.as_ref()
    }

    /// Whether there are multiple questions.
    #[must_use]
    pub const fn is_multi(&self) -> bool {
        self.questions.len() > 1
    }
}

/// `/permission` sheet offering to grant the agent read/write access to
/// the directory May was launched in.
#[derive(Debug)]
pub struct LaunchGrantState {
    /// The launch directory being offered.
    pub path: std::path::PathBuf,
    /// `workspace.toml` the decision is written to.
    pub config_path: std::path::PathBuf,
    /// Cursor over the grant options — grant first, read-only second.
    pub selected: usize,
}

/// `/permission` sheet deciding the launch repository's trust level. The
/// option list renders through the `ask_user` sheet; the answer is
/// persisted by the client and never reaches the agent.
#[derive(Debug)]
pub struct RepoTrustState {
    /// The option-list sheet state.
    pub ask: AskUserState,
    /// The repository's worktree root.
    pub worktree: std::path::PathBuf,
    /// Whether the remote is GitHub-backed.
    pub kind: may_config::repo_kind::RepoKind,
    /// `workspace.toml` the decision is written to.
    pub config_path: std::path::PathBuf,
}

/// Pending workspace-access confirmation shown in the TUI.
#[derive(Debug)]
pub struct WorkspaceConfirmState {
    /// Persisted request id.
    pub request_id: String,
    /// Directory the agent asks for.
    pub path: String,
    /// Why it asks.
    pub reason: String,
    /// The in-process request to answer; `None` when the agent runs in the
    /// daemon, which holds the waiting request.
    pub request: Option<WorkspaceRequest>,
}

/// Pending permission confirmation shown in the TUI.
#[derive(Debug)]
pub struct PermissionConfirmState {
    /// ID of the pending permission request being confirmed.
    pub request_id: String,
    /// The permission request being confirmed.
    pub request: may_protocol::session_runtime::PersistedPermissionRequestPayload,
    /// Whether the raw script shows instead of the reading.
    pub show_script: bool,
}

impl PermissionConfirmState {
    /// The file-edit reading the dialog renders as a diff, unless the raw
    /// script was asked for or the script does not reduce to a pure file edit.
    #[must_use]
    pub fn shown_reading(&self) -> Option<&may_protocol::command_reading::CommandReading> {
        self.request
            .reading
            .as_ref()
            .filter(|reading| reading.pure_edit_files().is_some() && !self.show_script)
    }
}

/// Status of Copilot OAuth authentication flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopilotAuthStatus {
    /// Requesting device code from GitHub
    RequestingCode,
    /// Waiting for user to authorize in browser
    WaitingForUser {
        /// User code shown for device authorization.
        user_code: String,
        /// URL the user must visit to authorize.
        verification_uri: String,
    },
    /// Successfully authenticated
    Success,
    /// Authentication failed
    Failed(String),
}

/// Status of `ChatGPT` OAuth authentication flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatgptAuthStatus {
    /// Talking to the `OpenAI` auth service (requesting a device code).
    Working,
    /// Browser flow: waiting for the user to authorize; the loopback listener
    /// on localhost:1455 will receive the callback.
    WaitingForCallback {
        /// Loopback URL shown to the user while awaiting the callback.
        url: String,
    },
    /// Device flow (SSH/headless): user authorizes on the verification page.
    WaitingForUser {
        /// User code shown for device authorization.
        user_code: String,
        /// URL the user must visit to authorize.
        verification_uri: String,
    },
    /// Successfully authenticated
    Success,
    /// Authentication failed
    Failed(String),
}

/// Status of xAI Grok OAuth authentication flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrokAuthStatus {
    /// Requesting device code from xAI
    RequestingCode,
    /// Waiting for user to authorize on the verification page
    WaitingForUser {
        /// User code shown for device authorization.
        user_code: String,
        /// URL the user must visit to authorize.
        verification_uri: String,
    },
    /// Successfully authenticated
    Success,
    /// Authentication failed
    Failed(String),
}

/// Status of `OpenRouter` OAuth login flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenrouterAuthStatus {
    /// Building the authorization URL / binding the callback listener.
    Working,
    /// Waiting for the browser callback on localhost:54549.
    WaitingForCallback {
        /// Authorization URL shown to the user.
        url: String,
    },
    /// Manual entry: the loopback callback cannot reach this machine, so the
    /// user pastes the redirect URL, the code, or an `sk-or-` key.
    ManualEntry {
        /// Authorization URL shown to the user.
        url: String,
        /// Input buffer collecting the pasted text.
        input: String,
    },
    /// Successfully authenticated
    Success,
    /// Authentication failed
    Failed(String),
}

/// One step of the local Quotio connection flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotioAuthStep {
    /// Finding Quotio.app and its bundled helper.
    CheckingApp,
    /// Verifying the helper's official code signature.
    VerifyingHelper,
    /// Running the helper's offline schema-2 probe.
    CheckingSchema,
    /// Reading supported `CLIProxyAPI` client-key entries.
    ImportingKey,
    /// Validating the imported key against the local model endpoint.
    CheckingModels,
}

/// Status of the `/login quotio` connection flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuotioAuthStatus {
    /// One local verification or import step is running.
    Working {
        /// Current step.
        step: QuotioAuthStep,
    },
    /// Quotio is connected and the provider was written.
    Success {
        /// Version string printed by the helper.
        version: String,
        /// Quotio.app bundle version when known.
        app_version: Option<String>,
        /// Models visible through the validated proxy key.
        model_count: usize,
    },
    /// The flow failed at `step`.
    Failed {
        /// Step that failed.
        step: QuotioAuthStep,
        /// Safe error detail.
        message: String,
    },
}

/// Which screen an OAuth flow returns to when it closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthReturn {
    /// Back to chat (flow started from a direct slash command).
    Chat,
    /// Back to the settings screen (flow started from a provider row).
    Config,
    /// Back to the `/login` picker (flow started there).
    Login,
}

/// One entry in the `/login` provider picker.
#[derive(Debug, Clone, Copy)]
pub struct LoginProvider {
    /// Stable identifier dispatched on selection.
    pub id: &'static str,
    /// Display name.
    pub name: &'static str,
    /// What the sign-in unlocks.
    pub detail: &'static str,
}

/// Providers offered by `/login`, in display order.
pub const LOGIN_PROVIDERS: &[LoginProvider] = &[
    LoginProvider {
        id: "chatgpt",
        name: "OpenAI",
        detail: "ChatGPT Plus/Pro subscription (Codex)",
    },
    LoginProvider {
        id: "grok",
        name: "xAI Grok",
        detail: "SuperGrok / X Premium+ subscription",
    },
    LoginProvider {
        id: "openrouter",
        name: "OpenRouter",
        detail: "one key for every model",
    },
    LoginProvider {
        id: "quotio",
        name: "Quotio",
        detail: "local proxy models and unified account quota",
    },
    LoginProvider {
        id: "github",
        name: "GitHub",
        detail: "github.com forge host (issues, PRs, CI)",
    },
    LoginProvider {
        id: "gitlab",
        name: "GitLab",
        detail: "gitlab.com or a self-hosted forge host",
    },
];

/// One step of a forge host's login, owned by `AppMode::ForgeAuth`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgeAuthStep {
    /// Pick the login mode: PAT, OAuth device flow, the host's CLI, or
    /// disconnect. `entries` is the offered modes, `selected` the row.
    PickMode {
        /// The host being configured.
        host: String,
        /// The selected mode row.
        selected: usize,
        /// Whether the host is currently configured (offers disconnect).
        configured: bool,
    },
    /// The host name, for a self-hosted forge.
    Host {
        /// The collected input.
        input: String,
    },
    /// The personal access token.
    Token {
        /// The host being configured.
        host: String,
        /// The collected input.
        input: String,
    },
    /// The OAuth application's `client_id`.
    ClientId {
        /// The host being configured.
        host: String,
        /// The collected input.
        input: String,
    },
    /// The device flow runs: the code the user types, the page it goes at,
    /// and what the last poll learned.
    Device {
        /// The host being configured.
        host: String,
        /// The `device_code` being polled.
        device_code: String,
        /// The code the user types.
        user_code: String,
        /// The page it goes at.
        verification_uri: String,
        /// `pending`, `slow_down`, `authorized`, or an error message.
        status: String,
    },
}

/// Character filter for paste validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteFilter {
    /// Allow all characters
    Any,
    /// Only alphanumeric, dash, underscore (for identifiers)
    Identifier,
    /// Alphanumeric, dash, underscore, slash, colon, dot, at-sign (forge
    /// repository specs: `owner/repo`, `gitlab:host/path`, clone URLs)
    ForgeRepo,
}

impl PasteFilter {
    /// Filter a string, keeping only valid characters.
    #[must_use]
    pub fn filter(self, s: &str) -> String {
        match self {
            Self::Any => s.to_string(),
            Self::Identifier => s
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
                .collect(),
            Self::ForgeRepo => s
                .chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '/' | ':' | '.' | '@'))
                .collect(),
        }
    }
}

/// Represents an active text input field for paste handling.
#[derive(Debug)]
pub enum ActiveTextInput<'a> {
    /// The chat composer: inserts at a cursor that is a byte offset on a
    /// grapheme boundary.
    Composer {
        /// The buffer being edited.
        input: &'a mut String,
        /// Byte offset of the cursor within the buffer.
        cursor: &'a mut usize,
    },
    /// A settings field whose cursor is a byte offset on a grapheme boundary
    Cursored {
        /// The buffer being edited.
        input: &'a mut String,
        /// Byte offset of the cursor within the buffer.
        cursor: &'a mut usize,
    },
    /// Simple input (append at end) with character filter
    Simple {
        /// The buffer being edited.
        input: &'a mut String,
        /// Filter deciding which characters are accepted.
        filter: PasteFilter,
    },
}

/// A visual cursor position in the rendered chat viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionPoint {
    /// Line in the rendered viewport.
    pub line: usize,
    /// Byte offset into the rendered line, on a char boundary.
    pub column: usize,
}

/// Drag selection in rendered chat content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSelection {
    /// Fixed end of the selection.
    pub anchor: SelectionPoint,
    /// Moving end of the selection.
    pub cursor: SelectionPoint,
}

impl TextSelection {
    /// Whether the selection covers zero cells.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.anchor == self.cursor
    }

    /// (start, end) ordering of the selection ends.
    #[must_use]
    pub fn normalized(&self) -> (SelectionPoint, SelectionPoint) {
        if (self.anchor.line, self.anchor.column) <= (self.cursor.line, self.cursor.column) {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    /// Word-shaped selection covering the char at the byte offset
    /// `point.column` in `text`: the maximal run of same-class characters
    /// around it. `None` when the column lands past the line's content or off
    /// a char boundary.
    #[must_use]
    pub fn word_at(text: &str, point: SelectionPoint) -> Option<Self> {
        let before = text.get(..point.column)?;
        let from_column = text.get(point.column..)?;
        let word = is_word_char(from_column.chars().next()?);
        let start = before
            .char_indices()
            .rev()
            .find(|&(_, c)| is_word_char(c) != word)
            .map_or(0, |(i, c)| i + c.len_utf8());
        let end = from_column
            .char_indices()
            .skip(1)
            .find(|&(_, c)| is_word_char(c) != word)
            .map_or(text.len(), |(i, _)| point.column + i);
        Some(Self {
            anchor: SelectionPoint {
                line: point.line,
                column: start,
            },
            cursor: SelectionPoint {
                line: point.line,
                column: end,
            },
        })
    }
}

/// Character class a double-click expands over: word characters form runs,
/// everything else (whitespace, punctuation) forms runs of its own.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// A status-line notice. Transient notices carry a deadline and clear once
/// it passes; a persistent notice is live state (a quota-reset wait) and
/// stays until its owner clears it.
#[derive(Debug, Clone)]
pub struct StatusNotice {
    /// Text shown in the status line.
    pub text: String,
    /// Deadline after which the notice clears; `None` marks a persistent
    /// notice.
    pub expires_at: Option<std::time::Instant>,
}

impl StatusNotice {
    /// A notice that clears itself `lifetime` after creation.
    pub fn transient(text: impl Into<String>, lifetime: std::time::Duration) -> Self {
        Self {
            text: text.into(),
            expires_at: Some(std::time::Instant::now() + lifetime),
        }
    }

    /// A notice that stays until cleared explicitly — live state, not a
    /// flash; only owners that know why it exists may set it.
    pub fn persistent(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            expires_at: None,
        }
    }

    /// Whether the notice survives until cleared explicitly.
    #[must_use]
    pub const fn is_persistent(&self) -> bool {
        self.expires_at.is_none()
    }

    /// Whether the notice's deadline passed at `now`. Persistent notices
    /// never expire.
    #[must_use]
    pub fn expired(&self, now: std::time::Instant) -> bool {
        self.expires_at.is_some_and(|deadline| now >= deadline)
    }

    /// Drop the notice in `slot` once its deadline has passed. Event-loop
    /// ticks call this so a transient notice disappears without user input.
    pub fn clear_expired(slot: &mut Option<Self>, now: std::time::Instant) {
        if slot.as_ref().is_some_and(|notice| notice.expired(now)) {
            *slot = None;
        }
    }
}

/// How long the context meter reads `Compacted` before the new usage.
///
/// Long enough to notice at a glance while working
/// elsewhere in the terminal, short enough that the figure it hides is
/// back before the user wonders about it.
pub const COMPACTED_HOLD: std::time::Duration = std::time::Duration::from_secs(3);

/// What the status bar's context meter shows: the usage figure, or the
/// state of a compaction in its place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompactionMeter {
    /// No compaction to report: the meter shows the context usage.
    #[default]
    Idle,
    /// A compaction is running.
    Compacting,
    /// A compaction finished; the meter reads `Compacted` until `until`.
    Compacted {
        /// When the meter returns to the usage figure.
        until: std::time::Instant,
    },
}

impl CompactionMeter {
    /// Follow the compaction to `phase`, reported at `now`. Only a compaction
    /// that replaced the context reads `Compacted`; any other end returns the
    /// meter to the usage figure.
    pub fn apply(&mut self, phase: may_client::client::CompactionPhase, now: std::time::Instant) {
        use may_client::client::CompactionPhase;
        *self = match phase {
            CompactionPhase::Started => Self::Compacting,
            CompactionPhase::Applied => Self::Compacted {
                until: now + COMPACTED_HOLD,
            },
            CompactionPhase::NothingToCompact
            | CompactionPhase::Failed
            | CompactionPhase::Discarded => Self::Idle,
        };
    }

    /// Return to the usage figure, as when the session changes.
    pub const fn cancel(&mut self) {
        *self = Self::Idle;
    }

    /// Whether `Compacted` is on screen, so ticks redraw until it clears.
    #[must_use]
    pub const fn is_holding(self) -> bool {
        matches!(self, Self::Compacted { .. })
    }

    /// Return to the usage figure once the hold has passed at `now`; ticks
    /// call this.
    pub fn clear_expired(&mut self, now: std::time::Instant) {
        if matches!(*self, Self::Compacted { until } if now >= until) {
            *self = Self::Idle;
        }
    }
}

/// MCP add server mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum McpAddMode {
    /// Not adding a server
    #[default]
    None,
    /// Entering server name
    Name,
    /// Entering command
    Command,
}

/// SSH add server mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SshAddMode {
    /// Not adding a server
    #[default]
    None,
    /// Entering server name
    Name,
    /// Entering SSH target
    Target,
}

/// Skill add mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SkillAddMode {
    /// Not adding a skill
    #[default]
    None,
    /// Entering a forge repository spec (`owner/repo`, `github:`/`gitlab:`
    /// binding or clone URL)
    ForgeRepo,
}

/// Config section tabs (like Claude Code's /config).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConfigSection {
    /// Provider list section.
    #[default]
    Providers,
    /// Model selection section.
    Models,
    /// Preferences section.
    Preferences,
}

impl ConfigSection {
    /// All sections for iteration.
    pub const ALL: &'static [Self] = &[Self::Providers, Self::Models, Self::Preferences];

    /// Display name for the section tab.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Providers => "Providers",
            Self::Models => "Models",
            Self::Preferences => "Preferences",
        }
    }

    /// Next section (Tab).
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Providers => Self::Models,
            Self::Models => Self::Preferences,
            Self::Preferences => Self::Providers,
        }
    }

    /// Previous section (Shift+Tab).
    #[must_use]
    pub const fn prev(self) -> Self {
        match self {
            Self::Providers => Self::Preferences,
            Self::Models => Self::Providers,
            Self::Preferences => Self::Models,
        }
    }
}

/// What field is being edited in the config screen.
#[derive(Debug, Clone, Default)]
pub enum ConfigEditMode {
    /// Not editing, just navigating
    #[default]
    None,
    /// Editing a text field (provider API key, base URL, etc.)
    Text {
        /// Current text being edited.
        input: String,
        /// Byte offset of the cursor within `input`, on a grapheme boundary.
        cursor: usize,
    },
    /// Selecting from a list (provider type, model list)
    List {
        /// Selectable items.
        items: Vec<String>,
        /// Index of the highlighted item.
        selected: usize,
    },
    /// Editing a custom provider (name, `base_url`, `api_key`)
    CustomProvider {
        /// Which field is focused (0=name, `1=base_url`, `2=api_key`)
        focused_field: usize,
        /// Provider name/ID
        name: String,
        /// Base URL (required)
        base_url: String,
        /// API key (optional)
        api_key: String,
        /// Byte offset of the cursor in the focused field, on a grapheme
        /// boundary
        cursor: usize,
        /// Whether we're editing an existing provider
        editing_existing: bool,
        /// Original name if editing existing
        original_name: Option<String>,
    },
}

/// Which setting the config screen's text edit writes to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConfigTextTarget {
    /// The selected row's primary value: API key, model list, preference.
    #[default]
    Primary,
    /// The selected provider's cache lifetime.
    CacheLifetime,
}

/// Unified config state for all sections.
#[derive(Debug)]
pub struct ConfigState {
    /// Current section (Tab to switch)
    pub section: ConfigSection,
    /// Selected row within current section
    pub selected: usize,
    /// Edit mode (text input, list selection, or none)
    pub edit_mode: ConfigEditMode,
    /// Setting the active text edit writes to
    pub text_target: ConfigTextTarget,
    /// Cached provider list for display
    pub provider_ids: Vec<String>,
    /// Whether we detected API key from env var
    pub key_from_env: bool,
    /// Name of env var the key was found in
    pub key_env_var_name: Option<String>,
}

impl Default for ConfigState {
    fn default() -> Self {
        Self {
            section: ConfigSection::Providers,
            selected: 0,
            edit_mode: ConfigEditMode::None,
            text_target: ConfigTextTarget::default(),
            provider_ids: Vec::new(),
            key_from_env: false,
            key_env_var_name: None,
        }
    }
}

impl ConfigState {
    /// Load provider IDs from config.
    pub fn load_providers(&mut self, config: &MayConfig) {
        self.provider_ids = config.provider.keys().cloned().collect();
        self.provider_ids.sort();
    }

    /// Get row count for current section.
    #[must_use]
    pub const fn row_count(&self, _config: &MayConfig) -> usize {
        match self.section {
            ConfigSection::Providers => self.provider_ids.len() + 1,
            ConfigSection::Models | ConfigSection::Preferences => 5,
        }
    }

    /// Check if currently editing a text field.
    #[must_use]
    pub const fn is_editing(&self) -> bool {
        !matches!(self.edit_mode, ConfigEditMode::None)
    }

    /// Start text editing mode.
    pub fn start_text_edit(&mut self, initial: &str) {
        self.text_target = ConfigTextTarget::Primary;
        let len = initial.len();
        self.edit_mode = ConfigEditMode::Text {
            input: initial.to_string(),
            cursor: len,
        };
    }

    /// Cancel editing.
    pub fn cancel_edit(&mut self) {
        self.text_target = ConfigTextTarget::Primary;
        self.edit_mode = ConfigEditMode::None;
    }

    /// Get current edit text (if in text edit mode).
    #[must_use]
    pub fn edit_text(&self) -> Option<(&str, usize)> {
        match &self.edit_mode {
            ConfigEditMode::Text { input, cursor } => Some((input, *cursor)),
            _ => None,
        }
    }

    /// Get mutable edit text.
    pub const fn edit_text_mut(&mut self) -> Option<(&mut String, &mut usize)> {
        match &mut self.edit_mode {
            ConfigEditMode::Text { input, cursor } => Some((input, cursor)),
            _ => None,
        }
    }
}

/// Try to detect API key from environment variables for the given provider.
#[must_use]
pub fn detect_api_key_from_env(provider: ProviderType) -> Option<(String, &'static str)> {
    let env_vars = match provider {
        ProviderType::Anthropic => &["ANTHROPIC_API_KEY", "CLAUDE_API_KEY"][..],
        ProviderType::OpenAI => &["OPENAI_API_KEY"][..],
        ProviderType::Google => &["GOOGLE_API_KEY", "GEMINI_API_KEY"][..],
        ProviderType::OpenRouter => &["OPENROUTER_API_KEY"][..],
        ProviderType::DeepSeek => &["DEEPSEEK_API_KEY"][..],
        ProviderType::Groq => &["GROQ_API_KEY"][..],
        ProviderType::Together => &["TOGETHER_API_KEY"][..],
        ProviderType::Mistral => &["MISTRAL_API_KEY"][..],
        ProviderType::XAI => &["XAI_API_KEY", "GROK_API_KEY"][..],
        ProviderType::Copilot
        | ProviderType::Chatgpt
        | ProviderType::Grok
        | ProviderType::Ollama
        | ProviderType::LMStudio
        | ProviderType::Quotio
        | ProviderType::Custom => return None,
    };

    for var_name in env_vars {
        if let Ok(key) = std::env::var(var_name)
            && !key.is_empty()
        {
            return Some((key, *var_name));
        }
    }
    None
}
#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{ResumePickerState, SelectionPoint, StatusNotice, TextSelection};

    fn point(line: usize, column: usize) -> SelectionPoint {
        SelectionPoint { line, column }
    }

    #[test]
    fn word_at_selects_the_word_run_around_the_column() {
        // Inside the word — the whole word is covered, whichever char is hit.
        for column in [2, 3, 4, 5] {
            let sel = TextSelection::word_at("a word here", point(0, column))
                .expect("column lands on 'word'");
            assert_eq!(
                sel.normalized(),
                (point(0, 2), point(0, 6)),
                "column {column}"
            );
        }

        // Word run at line start and line end.
        let sel = TextSelection::word_at("first second", point(0, 0)).unwrap();
        assert_eq!(sel.normalized(), (point(0, 0), point(0, 5)));
        let sel = TextSelection::word_at("first second", point(0, 11)).unwrap();
        assert_eq!(sel.normalized(), (point(0, 6), point(0, 12)));
    }

    #[test]
    fn word_at_treats_underscore_as_word_and_selects_punctuation_runs() {
        let sel = TextSelection::word_at("foo_bar baz", point(0, 4)).unwrap();
        assert_eq!(sel.normalized(), (point(0, 0), point(0, 7)));

        // A click on punctuation selects the punctuation run.
        let sel = TextSelection::word_at("a::b", point(0, 2)).unwrap();
        assert_eq!(sel.normalized(), (point(0, 1), point(0, 3)));
    }

    #[test]
    fn word_at_returns_none_past_the_content() {
        assert!(TextSelection::word_at("", point(0, 0)).is_none());
        assert!(TextSelection::word_at("abc", point(0, 3)).is_none());
        assert!(TextSelection::word_at("abc", point(0, 10)).is_none());
    }

    #[test]
    fn word_at_columns_are_byte_offsets_on_char_boundaries() {
        // "你好" is six bytes; the word run after the space starts at byte 7.
        let sel = TextSelection::word_at("你好 world", point(0, 8)).unwrap();
        assert_eq!(sel.normalized(), (point(0, 7), point(0, 12)));
        let sel = TextSelection::word_at("你好 world", point(0, 3)).unwrap();
        assert_eq!(sel.normalized(), (point(0, 0), point(0, 6)));
        // Off a char boundary, there is no word.
        assert!(TextSelection::word_at("你好 world", point(0, 1)).is_none());
    }

    #[test]
    fn word_at_covers_japanese_korean_and_emoji_text() {
        for (text, word) in [
            ("こんにちは 世界", "こんにちは"),
            ("안녕하세요 world", "안녕하세요"),
        ] {
            let sel = TextSelection::word_at(text, point(0, 3)).unwrap();
            assert_eq!(
                sel.normalized(),
                (point(0, 0), point(0, word.len())),
                "{text}"
            );
        }
        // The thumbs-up with a skin tone (8 bytes) is not a word character:
        // it forms one run with the spaces around it.
        let text = "a 👍🏽 b";
        let sel = TextSelection::word_at(text, point(0, 2)).unwrap();
        assert_eq!(sel.normalized(), (point(0, 1), point(0, 1 + 1 + 8 + 1)));
    }

    #[test]
    fn resume_picker_filters_title_cwd_and_id() {
        use std::path::PathBuf;

        use may_client::session::import::ForeignSessionSummary;

        let summary = |id: &str, title: &str, cwd: &str| ForeignSessionSummary {
            id: id.to_string(),
            path: PathBuf::from(id),
            cwd: Some(cwd.to_string()),
            title: title.to_string(),
            modified: None,
        };
        let sessions = vec![
            summary("aaaa-1111", "fix the picker", "/Users/lexoliu/Coding/may"),
            summary("bbbb-2222", "unrelated", "/tmp/other"),
        ];
        let picker = |search: &str| ResumePickerState {
            sessions: sessions.clone(),
            selected: 0,
            search: search.to_string(),
            loading: false,
        };
        assert_eq!(picker("").filtered(), vec![0, 1]);
        assert_eq!(picker("picker").filtered(), vec![0]);
        assert_eq!(picker("coding/may").filtered(), vec![0]);
        assert_eq!(picker("bbbb").filtered(), vec![1]);
    }

    #[test]
    fn transient_notice_clears_after_expiry() {
        let mut status = Some(StatusNotice::transient(
            "Copied selection",
            Duration::from_secs(2),
        ));

        // Before the deadline the notice stays.
        StatusNotice::clear_expired(&mut status, Instant::now());
        assert!(status.is_some());

        // Past the deadline the same sweep drops it.
        StatusNotice::clear_expired(&mut status, Instant::now() + Duration::from_secs(3));
        assert!(status.is_none());
    }

    #[test]
    fn every_transient_notice_expires() {
        let mut status = Some(StatusNotice::transient(
            "^C Press Ctrl+C again to exit",
            Duration::from_secs(2),
        ));

        StatusNotice::clear_expired(&mut status, Instant::now() + Duration::from_secs(3600));
        assert!(status.is_none());
    }

    #[test]
    fn persistent_notice_survives_the_sweep() {
        let mut status = Some(StatusNotice::persistent(
            "Usage limit reached — continuing automatically at 2am",
        ));

        StatusNotice::clear_expired(&mut status, Instant::now() + Duration::from_secs(3600));
        assert!(status.is_some());
    }
}
