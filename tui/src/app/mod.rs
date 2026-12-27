//! Application state and logic.

mod completion;
mod config;
mod model_picker;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use async_channel::Receiver;
use blocking::unblock;
use crossterm::event::{
    KeyCode, KeyModifiers, ModifierKeyCode, MouseButton, MouseEvent, MouseEventKind,
};
use executor_core::spawn;

use may_client::session::SessionManager;
use may_config::config::MayConfig;
use may_config::config::{ModelTier, ProviderType};
use may_protocol::profile::{PinnedItem, ProfileInfo, ProfileSessions};
use may_protocol::session_messages::{ChatMessage, MessageRole};
use may_protocol::session_runtime::PendingUserMessageMode;
use may_protocol::session_summary::{SessionId, SessionSummary};
use may_providers::models::FetchedModel;

use super::agent_event_adapter::{
    ToolEndKind, ToolStartKind, parse_tool_end, parse_tool_start, parse_tool_start_partial,
};
use super::clipboard::{
    ClipboardPasteResult, ImageManager, TextManager, download_image, is_image_url,
    pasted_image_path_candidate, read_clipboard, read_pasted_image_file, set_clipboard_html,
    set_clipboard_text,
};
use super::completion::{Completion, CompletionMode};
use super::error::{AppResult, TuiError};
use super::event::{AppEvent, EventSender};
use super::file_diff::FileDiffHandle;
use super::grapheme;
use super::history::InputHistory;
use super::queue::{Attachment, MessageQueue, PendingMessage};
use super::slash::SlashCommand;
use super::ui::chat::{ChatStream, ToolDisplay, TurnEnd, clamp_column_by_width};
use super::ui::file_picker::FilePicker;
use may_config::pasted_text;

/// User-facing message shown when a tool response cannot be sent to the session.
pub const ERR_TOOL_RESPONSE_SEND: &str = include_str!("../../texts/tool_response_send_failed.txt");

/// Two Esc presses within this window open the rewind picker.
const DOUBLE_ESC_WINDOW: std::time::Duration = std::time::Duration::from_millis(1000);

/// Two clicks at the same spot within this window select the word under
/// the cursor.
/// Rows one `Alt+Up`/`Alt+Down` press scrolls the sidebar.
const SIDEBAR_KEY_STEP_LINES: usize = 3;
const DOUBLE_CLICK_WINDOW: std::time::Duration = std::time::Duration::from_millis(500);

/// How long a transient status notice (e.g. "Copied selection") stays on
/// screen before it clears itself.
const STATUS_NOTICE_TTL: std::time::Duration = std::time::Duration::from_secs(2);

/// Status notice shown when attached pasted text can be inlined by pasting
/// the exact same content a second time.
const STATUS_TEXT_ATTACHED_REPASTE: &str = "Text attached — paste again to inline";
/// Status notice shown when attached pasted text exceeds the re-paste inline
/// limit and stays attached.
const STATUS_TEXT_ATTACHED: &str = "Text attached";
/// Status notice shown when re-pasting text that exceeds the re-paste inline
/// limit and is already attached.
const STATUS_TEXT_ALREADY_ATTACHED: &str = "Text already attached (too large to inline)";

/// Whether two selection columns (byte offsets into `line`) are at most one
/// character apart, the tolerance of a double click.
fn same_click_spot(line: &str, a: usize, b: usize) -> bool {
    let (low, high) = (a.min(b), a.max(b));
    line.get(low..high)
        .is_some_and(|between| between.char_indices().nth(1).is_none())
}

/// Agent event from aither-agent.
pub use aither_agent::{AgentError, AgentEvent, TimedEvent};
use aither_agent::{OutputKind, RunOutcome, ToolOrigin};

use super::state::{
    ActiveTextInput, AppMode, AskUserState, AuthReturn, ChatgptAuthStatus, ConfigEditMode,
    ConfigState, CopilotAuthStatus, GrokAuthStatus, ImageViewState, McpAddMode,
    OpenrouterAuthStatus, PasteFilter, QuitConfirmState, QuotioAuthStatus, ResumePickerState,
    SelectionPoint, SkillAddMode, SshAddMode, StatusNotice, TextSelection, detect_api_key_from_env,
};

/// Screen rect an inline image was painted into last frame — hit-tested on
/// clicks to open the zoom view.
#[derive(Debug)]
pub struct ImageRegion {
    /// Absolute screen area the image occupies.
    pub rect: ratatui::layout::Rect,
    /// Key of the decoded image in `image_cache`.
    pub key: String,
    /// Path or URL shown under the zoomed image.
    pub caption: String,
}
/// A suggested next prompt the daemon generated for a session.
#[derive(Debug)]
pub struct PromptSuggestion {
    /// Session the suggestion belongs to.
    pub session_id: String,
    /// The suggested prompt.
    pub text: String,
}

/// The suggested prompt while it belongs to the attached session and the
/// input is empty — the only state in which ghost text shows.
///
/// Field-level borrows keep it callable while another field is mutably
/// borrowed.
#[must_use]
pub fn visible_suggestion<'a>(
    prompt_suggestion: Option<&'a PromptSuggestion>,
    input: &str,
    current_session_id: Option<&str>,
) -> Option<&'a str> {
    let suggestion = prompt_suggestion?;
    (input.is_empty() && current_session_id == Some(suggestion.session_id.as_str()))
        .then_some(suggestion.text.as_str())
}

/// Application state (UI only - agent managed externally).
#[derive(Debug)]
pub struct App {
    /// Session manager
    pub session_manager: SessionManager,
    /// Configuration
    pub config: MayConfig,
    /// Config values the current agent worker was built from; a saved change
    /// to them replaces the worker.
    pub worker_settings: may_config::agent_settings::AgentLiveSettings,
    /// Current input text
    pub input: String,
    /// Input cursor position: a byte offset into `input` that always sits
    /// on a grapheme cluster boundary.
    pub cursor: usize,
    /// The daemon's suggested next prompt, drawn as ghost text while the
    /// input is empty; `Tab` lifts it into the draft.
    pub prompt_suggestion: Option<PromptSuggestion>,
    /// Pending attachments
    pub attachments: Vec<Attachment>,
    /// Chat stream for display
    pub chat: ChatStream,
    /// Scroll offset in chat (`usize::MAX` = follow bottom)
    pub scroll: usize,
    /// Whether chat input is shown (hidden during full-screen scroll)
    pub input_visible: bool,
    /// Last known content height (set during rendering for scroll normalization)
    pub content_height: AtomicUsize,
    /// View height (set during rendering for scroll normalization)
    pub view_height: AtomicUsize,
    /// Current mode
    pub mode: AppMode,
    /// Message queue
    pub queue: MessageQueue,
    /// Status-line notice; a transient one clears once its deadline passes.
    pub status: Option<StatusNotice>,
    /// Whether agent is currently processing
    pub processing: bool,
    /// File picker state (when in `FilePicker` mode)
    pub file_picker: Option<FilePicker>,
    /// Image manager for clipboard images
    pub image_manager: Option<ImageManager>,
    /// Text manager for clipboard text
    pub text_manager: Option<TextManager>,
    /// Input history for up/down navigation
    pub history: InputHistory,
    /// Input completion state
    pub completion: Completion,
    /// Session list for selection (when in `SessionSelect` mode)
    pub session_list: Vec<SessionSummary>,
    /// Selected session index (in filtered list)
    pub session_selected: usize,
    /// Session search query
    pub session_search: String,
    /// Session list scroll offset
    pub session_scroll: usize,
    /// Currently selected tool ID (for `ToolDetail` mode)
    pub selected_tool: Option<String>,
    /// Tool selection index in tool list
    pub selected_tool_index: usize,
    /// Scroll offset in tool detail view
    pub tool_detail_scroll: usize,
    /// Rows the help sheet is scrolled.
    pub help_scroll: u16,
    /// Unified configuration state (for Config mode)
    pub config_state: ConfigState,
    /// Selected index in model select popup
    pub model_select_index: usize,
    /// Available models for model select (cached)
    pub model_select_list: Vec<String>,
    /// Search query in the model select popup
    pub model_select_query: String,
    /// What selecting a model in `AppMode::ModelSelect` configures.
    pub model_select_purpose: ModelSelectPurpose,
    /// Last fetched provider catalog; seeds the next `/model` open so the
    /// picker does not paint the configured-only list while a fetch lands
    pub model_catalog: Vec<FetchedModel>,
    /// Effort rungs offered by the effort popup
    pub effort_ladder: Vec<&'static str>,
    /// What confirming the effort popup configures.
    pub effort_select_purpose: EffortSelectPurpose,
    /// Effort rungs each fetched model family serves, keyed by
    /// `(provider_id, family base)` — the `/effort` popup shows a family's
    /// own ladder when the catalog reports one.
    pub family_effort_rungs: may_providers::models::FamilyEffortRungs,
    /// When the current turn began; `None` while idle.
    pub turn_started_at: Option<std::time::Instant>,
    /// Selected index in the effort popup
    pub effort_index: usize,
    /// Session's stored reasoning effort as last reported by the daemon
    pub current_effort: Option<String>,
    /// Whether we need to run setup (config incomplete)
    pub needs_setup: bool,
    /// Current working directory (where May was launched)
    pub cwd: PathBuf,
    /// Whether quit confirmation is pending (Ctrl+C pressed once)
    pub quit_pending: bool,
    /// When the last Esc was handled in chat mode; a second Esc inside the
    /// window opens the rewind picker.
    pub last_esc_at: Option<std::time::Instant>,
    /// When thinking started (for thinking models)
    pub thinking_start: Option<std::time::Instant>,
    /// Copilot OAuth authentication status
    pub copilot_auth_status: Option<CopilotAuthStatus>,
    /// `ChatGPT` OAuth authentication status
    pub chatgpt_auth_status: Option<ChatgptAuthStatus>,
    /// xAI Grok OAuth authentication status
    pub grok_auth_status: Option<GrokAuthStatus>,
    /// `OpenRouter` OAuth authentication status
    pub openrouter_auth_status: Option<OpenrouterAuthStatus>,
    /// Quotio local connection status
    pub quotio_auth_status: Option<QuotioAuthStatus>,
    /// Selected row in the `/login` provider picker
    pub login_selected: usize,
    /// A forge login's current step, while `AppMode::ForgeAuth` runs.
    pub forge_auth: Option<crate::state::ForgeAuthStep>,
    /// Screen an OAuth flow returns to when it closes
    pub auth_return: AuthReturn,
    /// Tier being edited in `TierModelPicker` mode
    pub tier_picker_tier: Option<ModelTier>,
    /// All available models for tier picker
    pub tier_picker_models: Vec<FetchedModel>,
    /// Filtered models based on search query
    pub tier_picker_filtered: Vec<usize>,
    /// Selected index in filtered list
    pub tier_picker_selected: usize,
    /// Search query in tier picker
    pub tier_picker_query: String,
    /// Whether models are being fetched
    pub tier_picker_loading: bool,
    /// Receiver for fetched models (oneshot)
    pub model_fetch_rx: Option<Receiver<Vec<FetchedModel>>>,
    /// Receiver for provider catalogs merged into the model-select popup
    pub model_select_rx: Option<Receiver<Vec<FetchedModel>>>,
    /// Per-session file-diff worker (rebuilt on session switch)
    pub file_diffs: Option<FileDiffHandle>,
    /// The daemon's answers to clone-root requests, waiting to join tracking
    clone_roots: (
        async_channel::Sender<Vec<may_protocol::file_tracker::TrackedRootSpec>>,
        Receiver<Vec<may_protocol::file_tracker::TrackedRootSpec>>,
    ),
    /// Per-root session file changes shown in the sidebar's Changes
    /// section; refreshed from the diff worker's status outcomes.
    pub file_status: Vec<may_protocol::file_tracker::RootDiff>,
    /// Clone-based trust (`full` / `prs-only` / `local-branch`) hides the
    /// Changes section; PRs and issues carry the work instead.
    pub sidebar_file_changes: bool,
    /// Receiver for clipboard paste resolution (oneshot)
    pub clipboard_rx: Option<Receiver<Result<ClipboardPasteResult, TuiError>>>,
    /// Pending paste results waiting to be handled
    pub pending_paste_results: std::collections::VecDeque<PendingPaste>,
    /// Pending attachment jobs (clipboard read / download)
    pub pending_attachment_jobs: usize,
    /// Latest request's token usage; `prompt_tokens` is the status bar's
    /// context footprint since every request resends the whole context
    pub usage: Option<aither_core::llm::Usage>,
    /// Decode-speed measurement for the streaming response
    pub decode_meter: may_protocol::decode_meter::DecodeMeter,
    /// New Year greeting and fireworks
    pub new_year: crate::new_year::NewYearState,
    /// Spinner animation frame for the activity indicator above the status bar
    pub spinner_frame: usize,
    /// What the in-flight run is doing (thinking vs. producing output)
    pub activity_phase: crate::ui::chat::ActivityPhase,
    /// Context window size for current model
    pub context_window: Option<u32>,
    /// What the status bar's context meter shows in place of the usage while
    /// a compaction runs and just after it.
    pub compaction: crate::state::CompactionMeter,
    /// Current model being used by the agent
    pub current_model: Option<String>,
    /// MCP server info for display (cached)
    pub mcp_servers: Vec<may_harness::mcp::McpServerInfo>,
    /// Selected MCP server index
    pub mcp_selected: usize,
    /// MCP add mode (entering name/command)
    pub mcp_add_mode: McpAddMode,
    /// MCP add name input
    pub mcp_add_name: String,
    /// MCP add command input
    pub mcp_add_command: String,
    /// Selected SSH server index
    pub ssh_selected: usize,
    /// SSH add mode (entering name/target)
    pub ssh_add_mode: SshAddMode,
    /// SSH add name input
    pub ssh_add_name: String,
    /// SSH add target input (`user@host`)
    pub ssh_add_target: String,
    /// `/cloud`'s GitHub account input, while it is being typed; empty is
    /// the `gh` login's active account.
    pub cloud_login: Option<String>,
    /// `/cloud`'s machine type picker for a new cloud session, once the
    /// catalog arrived, with the selected row.
    pub cloud_machines: Option<(Vec<may_protocol::cloud::MachineType>, usize)>,
    /// Skill list for display
    pub skill_list: Vec<may_client::skill::SkillInfo>,
    /// Selected skill index
    pub skill_selected: usize,
    /// Skill scroll offset for long lists
    pub skill_scroll: usize,
    /// Skill add mode (entering a forge repository spec or searching)
    pub skill_add_mode: SkillAddMode,
    /// Forge repository spec input for skill installation
    pub skill_repo_input: String,
    /// Skill search query
    pub skill_search: String,

    // ── Profile state ─────────────────────────────────────────
    /// Available profiles (loaded at startup)
    pub profiles: Vec<ProfileInfo>,
    /// Currently active profile ID
    pub current_profile_id: Option<String>,
    /// Profile sessions for the current profile (pinned/regular/archived)
    pub profile_sessions: Option<ProfileSessions>,
    /// Selected profile index in `ProfileSelect` mode
    pub profile_selected: usize,
    /// Which sessions `SessionSelect` lists.
    pub session_view: super::state::SessionView,
    /// The task following the daemon's pushed session lists of a profile
    /// while `SessionSelect` is open.
    profile_follow: Option<(String, tokio::task::JoinHandle<()>)>,

    /// Event sender for spawning background tasks
    pub event_tx: EventSender,
    /// Terminal image rendering support (None if terminal doesn't support graphics)
    pub image_support: Option<super::ui::image::TerminalImageSupport>,
    /// Background of the input band, queried from the terminal at startup;
    /// `None` keeps the terminal's default background.
    pub band_bg: Option<ratatui::style::Color>,
    /// Image cache: URL -> fetched image state (for terminal image rendering)
    pub image_cache: ahash::AHashMap<String, super::ui::image::ImageState>,
    /// URLs currently being fetched (to avoid duplicate requests)
    pub image_fetching: ahash::AHashSet<String>,
    /// Image keys that failed to fetch or decode (avoids retry loops)
    pub image_failed: ahash::AHashSet<String>,
    /// Screen rects inline images were painted into last frame (click to zoom)
    pub image_regions: Vec<ImageRegion>,
    /// Image rect inside the zoom overlay — a click outside it closes the view
    pub image_view_area: Option<ratatui::layout::Rect>,
    /// `ChatLayout::scan_version` the last image-key scan ran on; `u64::MAX`
    /// forces the first scan. Markdown anchors are rescanned only when the
    /// laid-out set changed — on updates, never on an idle tick.
    pub last_image_scan_version: u64,
    /// Mouse/text selection in rendered chat content
    pub selection: Option<TextSelection>,
    /// Where the pointer last was inside the chat column (screen cell);
    /// the link under it shows its target and is underlined while Cmd or Ctrl is held.
    pub hover: Option<(u16, u16)>,
    /// Whether the terminal window currently holds focus.
    pub terminal_focused: bool,
    /// Modifier keys held down via Kitty keyboard modifier press/release events.
    pub held_modifiers: HeldModifiers,
    /// Open modifiers carried on the latest pointer event inside the chat column.
    pub pointer_modifiers: KeyModifiers,
    /// Live local host open modifiers (`Cmd`/`Ctrl`) cached while hovering.
    pub host_open_modifiers: KeyModifiers,
    /// Queries live local host open modifiers; replaced in tests.
    pub host_modifiers: std::sync::Arc<dyn HostModifierSource>,
    /// Opens link targets; replaced in tests.
    pub link_opener: std::sync::Arc<dyn super::ui::links::LinkOpener>,
    /// Laid-out chat transcript: the render cache, and the plain-text
    /// mirror (selection, copy, click hit-testing) of what was drawn.
    pub chat_layout: super::ui::chat_layout::ChatLayout,
    /// Timing breakdown of the last rendered frame (jank reporting).
    pub frame_stats: super::perf::FrameStats,
    /// When and where the last plain click finished; a second press at the
    /// same spot inside `DOUBLE_CLICK_WINDOW` selects the word under it.
    last_click: Option<(Instant, SelectionPoint)>,
    /// The session's background jobs and subagent runs in the daemon (set
    /// when the agent worker installs).
    pub background: Option<may_client::client::background::RemoteBackground>,
    /// Daemon that answers `/btw` when the agent runs there.
    pub btw_daemon: Option<may_client::client::DaemonClient>,
    /// The daemon's loopback TCP listener (`host:port`) as its health
    /// reports, when one serves — `<tunnel>` links resolve against it.
    pub daemon_addr: Option<String>,
    /// Right sidebar: task tree, linked issues (background lists come
    /// from `jobs` / `subagents`).
    pub sidebar: super::sidebar::SidebarState,
    /// Screen rect the chat column occupied last frame (mouse mapping).
    pub chat_area: ratatui::layout::Rect,
    /// Latest job list shown in `AppMode::Jobs`
    pub jobs: Vec<aither_sandbox::JobInfo>,
    /// Selected row in `AppMode::Jobs`
    pub jobs_selected: usize,
    /// The session's subagent runs in flight, as the daemon last reported
    /// them.
    pub subagents: Vec<may_client::subagent_tracker::SubagentRunSnapshot>,
    /// Active and retained multi-stage pipelines reported by the daemon.
    pub pipelines: Vec<may_client::client::background::WirePipeline>,
    /// Last live terminal-output read from the daemon.
    pub live_output_read_at: Option<std::time::Instant>,
    /// Prevents overlapping live terminal-output reads when the daemon lags.
    live_reads_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Last live pipeline-stage output poll against the daemon.
    pipeline_stage_poll_at: Option<std::time::Instant>,
    /// Prevents overlapping pipeline-stage output polls across 50 ms ticks.
    pipeline_stage_poll_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Buffered reasoning chunks awaiting the next throttled flush into `chat`.
    pending_reasoning: String,
    /// When streamed reasoning was last flushed into `chat`.
    reasoning_flushed_at: Option<std::time::Instant>,
    /// The lease of the run in flight, held from its start until the TUI has
    /// persisted its last message.
    pub run_guard: Option<may_client::session::SessionRunGuard>,
    /// Running terminal calls bound to registry jobs for live output.
    pub live_reads: std::collections::HashMap<String, LiveRead>,
    /// Tool calls still streaming their arguments, keyed by call id: the
    /// cumulative JSON `ToolCallDelta` fragments assembled so far, so the
    /// call's element can render before the canonical `ToolCallStart`.
    pub pending_tool_calls: std::collections::HashMap<String, PendingToolCall>,
    /// The tool of each call the provider runs itself and has not finished,
    /// keyed by call id: its end event does not name it.
    pub hosted_tool_calls: std::collections::HashMap<String, String>,
    /// Last time file-diff previews were requested for running calls.
    pub diff_preview_at: Option<std::time::Instant>,
    /// Session id whose file-diff configuration is currently being resolved
    /// off the UI thread, so repeated calls do not spawn duplicate work.
    file_diffs_loading_session: Option<String>,
    /// Loaded secret values for bash-mode masking and env injection, or why
    /// they could not be read: bash mode then refuses to run.
    pub secrets: Result<may_config::secrets::Secrets, may_config::secrets::SecretError>,
    /// The compiled secret shapes bash-mode masking recognizes.
    pub secret_patterns: may_config::secrets::SecretPatterns,
    /// Questions the agent asked that nobody answered yet, for the status bar.
    pub open_question_count: usize,
    /// The session's blocking state as the daemon last reported it on the
    /// `session_runtime` stream.
    pub session_runtime: may_client::client::SessionRuntimeSnapshot,
    /// Permission requests whose dialog was already opened, so a snapshot
    /// that still lists an answered request does not reopen it.
    shown_permission_requests: std::collections::HashSet<String>,
    /// Coverage of the session's worktree index, as the `session_index`
    /// stream last reported it; `None` until the first report or when the
    /// session is not in an indexed worktree.
    pub index_coverage: Option<may_client::client::IndexCoverage>,
    /// Whether the user is asleep, as the daemon last reported on the
    /// `sleep` stream.
    pub asleep: bool,
    /// Health reminders the daemon had raised when last reported; `None`
    /// until the first report.
    pub sleep_reminders: Option<u64>,
    /// Set when the last `session_index` report said repo-search could not
    /// be reached. The status bar shows a red cross instead of coverage.
    pub index_failed: bool,
    /// Waiting for the daemon's first index snapshot; the status bar shows a
    /// spinner meanwhile.
    pub index_loading: bool,
    /// Which open question `/questions` shows next, so repeated use walks
    /// through all of them.
    pub question_cursor: usize,
    /// The open question being answered when a blocking prompt took over the
    /// screen; it comes back, draft intact, when the prompt is done.
    parked_question: Option<AskUserState>,
}

/// Tracks modifier keys reported via Kitty keyboard press/release events so
/// `Cmd` (omitted by terminal mouse protocols) works for link hover and clicks.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HeldModifiers {
    left_super: bool,
    right_super: bool,
    left_control: bool,
    right_control: bool,
}

impl HeldModifiers {
    /// Update held state when a modifier key is pressed or released.
    pub const fn update(&mut self, key: ModifierKeyCode, pressed: bool) {
        match key {
            ModifierKeyCode::LeftSuper => self.left_super = pressed,
            ModifierKeyCode::RightSuper => self.right_super = pressed,
            ModifierKeyCode::LeftControl => self.left_control = pressed,
            ModifierKeyCode::RightControl => self.right_control = pressed,
            _ => {}
        }
    }

    /// Clear all held modifiers (e.g. when the terminal loses focus).
    pub const fn clear(&mut self) {
        *self = Self::new();
    }

    const fn new() -> Self {
        Self {
            left_super: false,
            right_super: false,
            left_control: false,
            right_control: false,
        }
    }

    /// Currently held modifiers expressed as `KeyModifiers`.
    #[must_use]
    pub const fn as_key_modifiers(self) -> KeyModifiers {
        let mut out = KeyModifiers::NONE;
        if self.left_super || self.right_super {
            out = out.union(KeyModifiers::SUPER);
        }
        if self.left_control || self.right_control {
            out = out.union(KeyModifiers::CONTROL);
        }
        out
    }
}

/// Source of live local OS open-link modifiers (`Cmd`/`Ctrl`) used when the
/// terminal does not report standalone modifier press/release events.
pub trait HostModifierSource: Send + Sync + std::fmt::Debug {
    /// Currently pressed local link-opening modifiers (`SUPER` / `CONTROL`).
    fn open_modifiers(&self) -> KeyModifiers;
}

/// Reads the local host's modifier flags on macOS (disabled over SSH).
#[derive(Debug, Clone, Copy)]
pub struct SystemHostModifiers {
    #[cfg(target_os = "macos")]
    local_session: bool,
}

impl SystemHostModifiers {
    /// Detect whether this process runs in a local graphical session.
    #[cfg(target_os = "macos")]
    #[must_use]
    pub fn detect() -> Self {
        let local_session =
            std::env::var_os("SSH_CONNECTION").is_none() && std::env::var_os("SSH_TTY").is_none();
        Self { local_session }
    }

    /// Detect whether this process runs in a local graphical session.
    #[cfg(not(target_os = "macos"))]
    #[must_use]
    pub const fn detect() -> Self {
        Self {}
    }
}

impl HostModifierSource for SystemHostModifiers {
    fn open_modifiers(&self) -> KeyModifiers {
        #[cfg(target_os = "macos")]
        {
            use objc2_core_graphics::{CGEventFlags, CGEventSource, CGEventSourceStateID};
            if !self.local_session {
                return KeyModifiers::NONE;
            }
            let flags = CGEventSource::flags_state(CGEventSourceStateID::CombinedSessionState);
            let mut out = KeyModifiers::NONE;
            if flags.contains(CGEventFlags::MaskCommand) {
                out |= KeyModifiers::SUPER;
            }
            if flags.contains(CGEventFlags::MaskControl) {
                out |= KeyModifiers::CONTROL;
            }
            out
        }
        #[cfg(not(target_os = "macos"))]
        {
            KeyModifiers::NONE
        }
    }
}

/// A paste queued for the main loop: either text applied through the
/// terminal-paste path or a result destined for an attachment.
#[derive(Debug)]
pub enum PendingPaste {
    /// Text applied like a terminal paste: into the focused input when it
    /// fits, or an attachment when it is large.
    Input(String),
    /// Clipboard read or large terminal paste that becomes an attachment
    /// (image or pasted text), or a clipboard failure to report.
    Attachment(Result<ClipboardPasteResult, TuiError>),
}

/// Live-output read state for a running terminal call bound to a
/// job-registry task.
#[derive(Debug)]
pub struct LiveRead {
    /// Registry job PID the call was bound to.
    pub pid: u32,
    /// Byte cursor into the task's output buffer.
    pub cursor: usize,
    /// Trailing bytes of an incomplete multi-byte UTF-8 sequence, held for
    /// the next chunk so the live preview never shows mojibake.
    pub pending: Vec<u8>,
}

/// A tool call whose arguments are still streaming in.
#[derive(Debug, Default)]
pub struct PendingToolCall {
    /// Tool name; empty until the first named fragment arrives.
    pub name: String,
    /// Cumulative arguments JSON — fragments concatenate into the call's
    /// full payload.
    pub arguments: String,
    /// The canonical `ToolCallStart` landed; later deltas are stale and
    /// must not regress the fully-parsed display.
    pub started: bool,
    /// Unprojected fragments arrived since the last partial-JSON display update.
    pub dirty: bool,
    /// When this call's partial arguments were last parsed and projected.
    pub last_projected_at: Option<std::time::Instant>,
}

/// Resets an in-flight `AtomicBool` guard when dropped, even if the async task
/// exits early or panics.
struct InFlightReset(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for InFlightReset {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Length of `buf`'s longest prefix that ends on a UTF-8 boundary —
/// everything except a possibly incomplete trailing multi-byte sequence.
pub(super) fn utf8_complete_len(buf: &[u8]) -> usize {
    let mut valid = 0;
    loop {
        match std::str::from_utf8(&buf[valid..]) {
            Ok(_) => return buf.len(),
            Err(error) => {
                valid += error.valid_up_to();
                match error.error_len() {
                    Some(bad) => valid += bad,
                    None => return valid,
                }
            }
        }
    }
}

/// How often live terminal output is read from the daemon while calls run.
const LIVE_OUTPUT_READ_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);
/// Minimum cadence between background pipeline-stage output polls.
const PIPELINE_STAGE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);
/// Minimum interval between progressive partial-JSON tool-call projections.
const TOOL_DELTA_PROJECTION_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);
/// Minimum interval between streaming reasoning markdown flushes.
const REASONING_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// Base URL `<tunnel id>` tags of `session` resolve against in the TUI: the
/// session's tunnels on the daemon's loopback listener. A tunnel is named by
/// a word of its session's ids, so the session is part of its address.
fn tunnel_base(config: &MayConfig, listener: Option<&str>, session: Option<&SessionId>) -> String {
    let host = listener.map_or_else(
        || {
            format!(
                "localhost:{}",
                config
                    .daemon
                    .port
                    .unwrap_or(may_protocol::daemon_api::DEFAULT_PORT)
            )
        },
        ToString::to_string,
    );
    session.map_or_else(
        || format!("http://{host}/tunnel"),
        |session| format!("http://{host}/tunnel/{session}"),
    )
}

/// The conversation rows of one turn seen so far while history is rebuilt.
#[derive(Default)]
struct HistoryTurn {
    started: Option<jiff::Timestamp>,
    last: Option<jiff::Timestamp>,
    /// The turn's latest row is a reply: a run ends with one.
    replied: bool,
    /// Why the turn ended, from its stored end row; `None` while the turn
    /// is still running or predates the record.
    end: Option<may_protocol::session_messages::TurnEndKind>,
}

impl HistoryTurn {
    fn note(&mut self, msg: &ChatMessage) {
        if !matches!(
            msg.role,
            MessageRole::User | MessageRole::Assistant | MessageRole::Tool
        ) {
            return;
        }
        if let Some(at) = msg.timestamp {
            self.started.get_or_insert(at);
            self.last = Some(at);
        }
        self.replied = msg.role == MessageRole::Assistant;
    }

    /// Whole seconds from the turn's first row to its last.
    fn seconds(&self) -> u64 {
        match (self.started, self.last) {
            (Some(started), Some(last)) => {
                u64::try_from(last.duration_since(started).as_secs()).unwrap_or(0)
            }
            _ => 0,
        }
    }
}

impl App {
    /// Create a new application.
    /// `image_support` should be detected before entering raw mode using `TerminalImageSupport::detect()`.
    ///
    /// # Errors
    ///
    /// Returns [`TuiError`] if the May configuration cannot be loaded or the session
    /// manager cannot be initialized.
    pub async fn new(
        event_tx: EventSender,
        image_support: Option<super::ui::image::TerminalImageSupport>,
    ) -> AppResult<Self> {
        let mut config = MayConfig::load().await.map_err(TuiError::LoadConfig)?;
        let session_manager = SessionManager::new().await?;

        // Auto-detect API keys from environment variables
        let mut env_providers_added = Vec::new();
        for provider_type in ProviderType::ALL {
            if let Some((key, var_name)) = detect_api_key_from_env(*provider_type) {
                let provider_id = provider_type.short_name();
                // Only add if not already configured
                if !config.provider.contains_key(provider_id) {
                    let mut instance = may_config::config::ProviderInstance::new(*provider_type);
                    instance.api_key = Some(key);
                    config.upsert_provider(provider_id, instance);
                    env_providers_added.push((provider_id.to_string(), var_name));
                }
            }
        }

        // If we added providers from env, populate models and save
        if !env_providers_added.is_empty() {
            // Auto-populate models if empty
            if config.models.is_empty() {
                let available = config.available_models();
                for model in available {
                    if let Some(tier) = model.tier {
                        config.models.add_model(tier, &model.id, &model.provider_id);
                    }
                }
            }
            if let Err(e) = config.clone().save().await {
                tracing::error!("Failed to save config after env detection: {}", e);
            }
        }

        // Build status message for env-detected providers
        let status = if env_providers_added.is_empty() {
            None
        } else {
            let names: Vec<_> = env_providers_added
                .iter()
                .map(|(id, _)| id.as_str())
                .collect();
            Some(StatusNotice::transient(
                format!("Auto-configured from env: {}", names.join(", ")),
                STATUS_NOTICE_TTL,
            ))
        };

        let secrets = {
            let may_dir = session_manager.may_dir().to_path_buf();
            let config_for_secrets = config.clone();
            unblock(move || {
                may_config::secrets::Secrets::load(
                    &may_config::secrets::SecretStore::new(&may_dir),
                    &config_for_secrets,
                )
            })
            .await
        };

        Ok(Self::with_parts(
            config,
            session_manager,
            event_tx,
            image_support,
            status,
            secrets,
        ))
    }

    /// Builds the application state around an already loaded configuration
    /// and session manager; the part of [`Self::new`] that touches neither
    /// the home directory nor the environment.
    fn with_parts(
        config: MayConfig,
        session_manager: SessionManager,
        event_tx: EventSender,
        image_support: Option<super::ui::image::TerminalImageSupport>,
        status: Option<StatusNotice>,
        secrets: Result<may_config::secrets::Secrets, may_config::secrets::SecretError>,
    ) -> Self {
        let needs_setup = !config.is_configured();
        let tunnel_base = tunnel_base(
            &config,
            None,
            session_manager.current().map(|session| &session.id),
        );
        // Always start in Chat mode - show inline message if not configured
        let mode = AppMode::Chat;

        // Initialize config state
        let mut config_state = ConfigState::default();
        config_state.load_providers(&config);

        // Profiles load once the daemon is attached (`load_profiles`).
        let profiles = Vec::new();
        let current_profile_id = None;

        // Load input history
        let history = InputHistory::new(session_manager.may_dir());

        // Initialize completion
        let completion = Completion::new();

        // Get current working directory
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

        let current_model = config.last_model.as_ref().map(ToString::to_string);

        Self {
            secret_patterns: may_config::secrets::SecretPatterns::default(),
            session_manager,
            worker_settings: may_config::agent_settings::AgentLiveSettings::of(&config),
            config,
            input: String::new(),
            cursor: 0,
            prompt_suggestion: None,
            attachments: Vec::new(),
            chat: ChatStream::new().with_tunnel_base(tunnel_base),
            scroll: usize::MAX, // Follow bottom by default
            input_visible: true,
            content_height: AtomicUsize::new(0),
            view_height: AtomicUsize::new(0),
            mode,
            queue: MessageQueue::new(),
            status,
            processing: false,
            file_picker: None,
            image_manager: None,
            text_manager: None,
            history,
            completion,
            session_list: Vec::new(),
            session_selected: 0,
            session_search: String::new(),
            session_scroll: 0,
            selected_tool: None,
            selected_tool_index: 0,
            tool_detail_scroll: 0,
            help_scroll: 0,
            config_state,
            model_select_index: 0,
            model_select_list: Vec::new(),
            model_select_query: String::new(),
            model_select_purpose: ModelSelectPurpose::SessionModel,
            model_catalog: Vec::new(),
            effort_ladder: Vec::new(),
            effort_select_purpose: EffortSelectPurpose::Session,
            family_effort_rungs: std::collections::HashMap::new(),
            turn_started_at: None,
            effort_index: 0,
            current_effort: None,
            needs_setup,
            cwd,
            quit_pending: false,
            last_esc_at: None,
            thinking_start: None,
            copilot_auth_status: None,
            chatgpt_auth_status: None,
            grok_auth_status: None,
            openrouter_auth_status: None,
            quotio_auth_status: None,
            login_selected: 0,
            forge_auth: None,
            auth_return: AuthReturn::Config,
            tier_picker_tier: None,
            tier_picker_models: Vec::new(),
            tier_picker_filtered: Vec::new(),
            tier_picker_selected: 0,
            tier_picker_query: String::new(),
            tier_picker_loading: false,
            model_fetch_rx: None,
            model_select_rx: None,
            file_diffs: None,
            clone_roots: async_channel::unbounded(),
            file_status: Vec::new(),
            sidebar_file_changes: true,
            clipboard_rx: None,
            pending_paste_results: std::collections::VecDeque::new(),
            pending_attachment_jobs: 0,
            usage: None,
            decode_meter: may_protocol::decode_meter::DecodeMeter::default(),
            new_year: crate::new_year::NewYearState::default(),
            spinner_frame: 0,
            activity_phase: crate::ui::chat::ActivityPhase::Stage(
                may_client::client::TurnStage::Preparing,
            ),
            context_window: None,
            compaction: crate::state::CompactionMeter::default(),
            current_model,
            mcp_servers: Vec::new(),
            mcp_selected: 0,
            mcp_add_mode: McpAddMode::None,
            mcp_add_name: String::new(),
            mcp_add_command: String::new(),
            ssh_selected: 0,
            ssh_add_mode: SshAddMode::None,
            ssh_add_name: String::new(),
            ssh_add_target: String::new(),
            cloud_login: None,
            cloud_machines: None,
            skill_list: Vec::new(),
            skill_selected: 0,
            skill_scroll: 0,
            skill_add_mode: SkillAddMode::None,
            skill_repo_input: String::new(),
            skill_search: String::new(),

            profiles,
            current_profile_id,
            profile_sessions: None,
            profile_selected: 0,
            session_view: super::state::SessionView::default(),
            profile_follow: None,

            event_tx,
            image_support,
            image_cache: ahash::AHashMap::new(),
            image_fetching: ahash::AHashSet::new(),
            image_failed: ahash::AHashSet::new(),
            image_regions: Vec::new(),
            image_view_area: None,
            last_image_scan_version: u64::MAX,
            selection: None,
            hover: None,
            terminal_focused: true,
            held_modifiers: HeldModifiers::default(),
            pointer_modifiers: KeyModifiers::NONE,
            host_open_modifiers: KeyModifiers::NONE,
            host_modifiers: std::sync::Arc::new(SystemHostModifiers::detect()),
            link_opener: std::sync::Arc::new(super::ui::links::SystemOpener),
            chat_layout: super::ui::chat_layout::ChatLayout::default(),
            frame_stats: super::perf::FrameStats::default(),
            last_click: None,
            background: None,
            btw_daemon: None,
            daemon_addr: None,
            sidebar: super::sidebar::SidebarState::default(),
            chat_area: ratatui::layout::Rect::default(),
            band_bg: None,
            jobs: Vec::new(),
            jobs_selected: 0,
            subagents: Vec::new(),
            pipelines: Vec::new(),
            live_output_read_at: None,
            live_reads_in_flight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pipeline_stage_poll_at: None,
            pipeline_stage_poll_in_flight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                false,
            )),
            pending_reasoning: String::new(),
            reasoning_flushed_at: None,
            run_guard: None,
            live_reads: std::collections::HashMap::new(),
            pending_tool_calls: std::collections::HashMap::new(),
            hosted_tool_calls: std::collections::HashMap::new(),
            diff_preview_at: None,
            file_diffs_loading_session: None,
            secrets,
            open_question_count: 0,
            session_runtime: may_client::client::SessionRuntimeSnapshot::default(),
            shown_permission_requests: std::collections::HashSet::new(),
            index_coverage: None,
            asleep: false,
            sleep_reminders: None,
            index_failed: false,
            index_loading: false,
            question_cursor: 0,
            parked_question: None,
        }
    }

    /// Probe an SSH server off the event loop; `ssh_probed` receives the
    /// result.
    pub fn start_ssh_probe(&mut self, name: String, target: String) {
        self.set_persistent_status(format!("Probing SSH server: {name}"));
        let tx = self.event_tx.clone();
        spawn(async move {
            let result = may_config::config::SshServerConfig::probe(name.clone(), target)
                .await
                .map_err(|error| error.to_string());
            let _ = tx.send(AppEvent::SshProbed { name, result }).await;
        })
        .detach();
    }

    /// The profile the TUI is on, as last loaded.
    pub fn current_profile(&self) -> Option<&ProfileInfo> {
        let id = self
            .current_profile_id
            .as_deref()
            .or_else(|| self.session_manager.current_profile_id())?;
        self.profiles.iter().find(|profile| profile.id == id)
    }

    /// Toggles `name` in the active profile's attached SSH servers and returns
    /// `(profile_id, updated_server_names, attached_now)`.
    pub fn toggle_ssh_attachment(&mut self, name: &str) -> Option<(String, Vec<String>, bool)> {
        let id = self
            .current_profile_id
            .as_deref()
            .or_else(|| self.session_manager.current_profile_id())?
            .to_owned();
        let profile = self.profiles.iter_mut().find(|profile| profile.id == id)?;
        let attached_now = if let Some(pos) = profile
            .remote_attachments
            .iter()
            .position(|existing| existing == name)
        {
            profile.remote_attachments.remove(pos);
            false
        } else {
            profile.remote_attachments.push(name.to_string());
            true
        };
        Some((id, profile.remote_attachments.clone(), attached_now))
    }

    /// Removes `name` from every cached profile's attached SSH servers.
    pub fn prune_ssh_attachment(&mut self, name: &str) {
        for profile in &mut self.profiles {
            profile
                .remote_attachments
                .retain(|existing| existing != name);
        }
    }

    /// Set up GitHub Codespaces for the current profile as `login`, or the
    /// `gh` login's active account; [`Self::cloud_configured`] receives the
    /// daemon's answer.
    pub fn start_codespaces_setup(&mut self, login: Option<String>) {
        #[derive(serde::Serialize)]
        struct Setup {
            login: Option<String>,
        }
        self.set_persistent_status("Checking the GitHub account for Codespaces...");
        self.request_cloud_change(move |client, path| async move {
            client.put::<_, ProfileInfo>(&path, &Setup { login }).await
        });
    }

    /// Remove the current profile's Codespaces account.
    pub fn start_codespaces_removal(&mut self) {
        self.set_persistent_status("Removing the Codespaces account...");
        self.request_cloud_change(|client, path| async move {
            client.delete::<ProfileInfo>(&path).await
        });
    }

    fn request_cloud_change<F, Fut>(&self, call: F)
    where
        F: FnOnce(may_client::client::DaemonClient, String) -> Fut + Send + 'static,
        Fut: Future<Output = Result<ProfileInfo, may_client::client::DaemonClientError>> + Send,
    {
        let tx = self.event_tx.clone();
        let target = self
            .session_manager
            .current_profile_id()
            .map(ToOwned::to_owned)
            .ok_or_else(|| "no profile is selected".to_owned())
            .and_then(|id| {
                self.session_manager
                    .daemon_handle()
                    .map(|client| (client, id))
                    .map_err(|error| error.to_string())
            });
        spawn(async move {
            let result = match target {
                Ok((client, id)) => call(client, format!("/api/profiles/{id}/cloud/codespaces"))
                    .await
                    .map_err(|error| error.reason()),
                Err(error) => Err(error),
            };
            let _ = tx.send(AppEvent::CloudConfigured(result)).await;
        })
        .detach();
    }

    /// List the machine types a new cloud session of the launch's
    /// repository may start on; [`Self::cloud_catalog_loaded`] receives
    /// them.
    pub fn start_cloud_catalog(&mut self) {
        #[derive(serde::Serialize)]
        struct Catalog {
            repo: Option<String>,
        }
        #[derive(serde::Deserialize)]
        struct Listed {
            machines: Vec<may_protocol::cloud::MachineType>,
        }
        self.set_persistent_status("Listing the codespace machine types...");
        let tx = self.event_tx.clone();
        let (repo, cwd) = self.session_manager.launch_place();
        let target = self
            .session_manager
            .current_profile_id()
            .map(ToOwned::to_owned)
            .ok_or_else(|| "no profile is selected".to_owned())
            .and_then(|id| {
                self.session_manager
                    .daemon_handle()
                    .map(|client| (client, id))
                    .map_err(|error| error.to_string())
            });
        spawn(async move {
            let result = match target {
                Ok((client, id)) => {
                    let repo = blocking::unblock(move || {
                        may_client::session::cloud_repository(repo.as_deref(), cwd.as_deref())
                    })
                    .await;
                    client
                        .post::<_, Listed>(
                            &format!("/api/profiles/{id}/cloud/codespaces/catalog"),
                            &Catalog { repo },
                        )
                        .await
                        .map(|listed| listed.machines)
                        .map_err(|error| error.reason())
                }
                Err(error) => Err(error),
            };
            let _ = tx.send(AppEvent::CloudCatalog(result)).await;
        })
        .detach();
    }

    /// Show the machine type picker the catalog fills.
    pub fn cloud_catalog_loaded(
        &mut self,
        result: Result<Vec<may_protocol::cloud::MachineType>, String>,
    ) {
        self.clear_persistent_status();
        match result {
            Ok(machines) if machines.is_empty() => self
                .chat
                .push_error("GitHub offers no codespace machine types for this repository"),
            Ok(machines) => self.cloud_machines = Some((machines, 0)),
            Err(error) => self
                .chat
                .push_error(&format!("Listing codespace machines failed: {error}")),
        }
    }

    /// Show a step of bringing the current cloud session's machine up: the
    /// status line carries the wait until the machine serves the session.
    pub fn cloud_session_step(&mut self, event: &may_client::daemon::types::CloudSessionEvent) {
        use may_client::daemon::types::CloudSessionPhase;

        if self
            .session_manager
            .current()
            .is_none_or(|session| session.id.as_str() != event.session_id)
        {
            return;
        }
        let step = match event.phase {
            CloudSessionPhase::Creating => "Creating the codespace...",
            CloudSessionPhase::Starting => "Starting the codespace...",
            CloudSessionPhase::Checking => "Checking May on the codespace...",
            CloudSessionPhase::Downloading => "Downloading May for the codespace...",
            CloudSessionPhase::Installing => "Installing May on the codespace...",
            CloudSessionPhase::Cloning => "Cloning the repository into the codespace...",
            CloudSessionPhase::StartingDaemon => "Starting May on the codespace...",
            CloudSessionPhase::Connecting => "Connecting to the codespace...",
            CloudSessionPhase::Ready => {
                self.clear_persistent_status();
                self.set_status("The codespace serves this session");
                return;
            }
            CloudSessionPhase::Failed => {
                self.clear_persistent_status();
                self.chat.push_error(&format!(
                    "The session's codespace could not be brought up: {}",
                    event.error.as_deref().unwrap_or("no reason given")
                ));
                return;
            }
        };
        self.set_persistent_status(step);
    }

    /// Show a `/cloud` change the daemon answered: the profile it returned
    /// replaces the loaded one.
    pub fn cloud_configured(&mut self, result: Result<ProfileInfo, String>) {
        self.clear_persistent_status();
        match result {
            Ok(profile) => {
                let message = profile.cloud.codespaces.as_ref().map_or_else(
                    || "Codespaces account removed".to_owned(),
                    |account| format!("Codespaces set up as {}", account.login),
                );
                match self
                    .profiles
                    .iter_mut()
                    .find(|known| known.id == profile.id)
                {
                    Some(known) => *known = profile,
                    None => self.profiles.push(profile),
                }
                self.set_status(message);
            }
            Err(error) => self
                .chat
                .push_error(&format!("Cloud setup failed: {error}")),
        }
    }

    /// Add a probed SSH server to the config, or show why the probe failed.
    /// Returns whether the config changed and must be saved.
    pub fn ssh_probed(
        &mut self,
        name: &str,
        result: Result<may_config::config::SshServerConfig, String>,
    ) -> bool {
        match result {
            Err(error) => {
                self.status = None;
                self.chat
                    .push_error(&format!("Failed to add SSH server {name}: {error}"));
                false
            }
            Ok(server) => {
                self.config.upsert_ssh_server(server);
                self.set_status(format!("Added SSH server: {name}"));
                if self.ssh_selected + 1 < self.config.ssh_servers.len() {
                    self.ssh_selected = self.config.ssh_servers.len() - 1;
                }
                true
            }
        }
    }

    /// Persist `self.config`. Connected to the daemon, the write goes
    /// through `PUT /api/config` — read, overlaid with the sections the TUI
    /// manages, written back — so the daemon stays authoritative and its
    /// own untouched sections survive the save. Without a daemon the TUI
    /// writes the config file itself.
    pub(crate) fn persist_config_background(&self) {
        let tx = self.event_tx.clone();
        let config = self.config.clone();
        let client = self
            .btw_daemon
            .clone()
            .or_else(|| self.session_manager.daemon_handle().ok());
        spawn(async move {
            let result = match client {
                Some(client) => config::persist_config_via_daemon(&client, &config).await,
                None => config.save().await.map_err(TuiError::from),
            };
            let _ = tx.send(AppEvent::ConfigSaved(result)).await;
        })
        .detach();
    }

    /// Create or rebuild the file-diff worker for the current session.
    ///
    /// Clone-based trust tracks session clones only (sidebar hides Changes).
    /// Direct-checkout trust tracks this worktree and excludes nested git
    /// worktrees. Container-profile sessions are skipped: their writes land
    /// inside the container where host-side git cannot see them.
    fn ensure_file_diffs(&mut self) {
        // An ephemeral session has no dirs on disk yet; its filebase is
        // created when the session materializes.
        let Some(session) = self
            .session_manager
            .current()
            .filter(|session| session.persisted)
        else {
            self.file_diffs = None;
            self.file_diffs_loading_session = None;
            self.file_status.clear();
            return;
        };
        let session_id = session.id.as_str().to_string();
        if self
            .file_diffs
            .as_ref()
            .is_some_and(|handle| handle.session_id() == session_id)
            || self.file_diffs_loading_session.as_deref() == Some(session_id.as_str())
        {
            return;
        }

        let is_container = session
            .profile_id
            .as_deref()
            .or(self.current_profile_id.as_deref())
            .and_then(|pid| self.profiles.iter().find(|profile| profile.id == pid))
            .is_some_and(|profile| {
                matches!(
                    profile.environment.kind(),
                    may_protocol::profile::ProfileEnvironment::Container { .. }
                )
            });
        if is_container {
            self.file_diffs = None;
            self.file_diffs_loading_session = None;
            self.file_status.clear();
            return;
        }

        self.file_diffs_loading_session = Some(session_id.clone());
        let sandbox_dir = session.sandbox_dir.clone();
        let cwd = self.cwd.clone();
        let tx = self.event_tx.clone();
        unblock(move || {
            let session_paths = may_protocol::session_layout::SessionPaths::new(sandbox_dir);
            let config =
                may_client::workspace::WorkspaceConfig::load(&session_paths.workspace_config())
                    .ok();
            // Inside a worktree the effective trust decides: only an explicit
            // `local` decision writes the checkout directly.
            let clones_work = may_client::repo_search::worktree_root(&cwd)
                .and_then(|worktree| may_client::issue::repository_identity(&worktree).ok())
                .is_some_and(|key| {
                    config.as_ref().is_none_or(|config| {
                        may_client::trust::effective_for(config, &key).clones_work()
                    })
                });
            // With clones, the daemon's registry names the roots; they join
            // tracking when its answer arrives.
            let mut roots = Vec::new();
            if !clones_work {
                if let Some(config) = &config {
                    if !config.has_write_access(&cwd) {
                        roots.push(may_protocol::file_tracker::TrackedRootSpec::checkout(
                            cwd.clone(),
                        ));
                    }
                    roots.extend(
                        config
                            .workdirs
                            .iter()
                            .filter(|dir| {
                                dir.permission == may_client::workspace::Permission::ReadWrite
                            })
                            .map(|dir| {
                                may_protocol::file_tracker::TrackedRootSpec::checkout(
                                    dir.path.clone(),
                                )
                            }),
                    );
                } else {
                    roots.push(may_protocol::file_tracker::TrackedRootSpec::checkout(cwd));
                }
            }
            let filebase_dir = session_paths.root().join("filebase");
            let _ = tx.try_send(AppEvent::FileDiffsPrepared {
                session_id,
                filebase_dir,
                roots,
                clones_work,
            });
        })
        .detach();
    }

    /// Install the file-diff worker once its workspace config and worktree
    /// trust finish resolving off the UI thread.
    pub(super) fn apply_file_diffs_prepared(
        &mut self,
        session_id: &str,
        filebase_dir: PathBuf,
        roots: Vec<may_protocol::file_tracker::TrackedRootSpec>,
        clones_work: bool,
    ) {
        if self.file_diffs_loading_session.as_deref() == Some(session_id) {
            self.file_diffs_loading_session = None;
        }
        let still_current = self
            .session_manager
            .current()
            .filter(|session| session.persisted)
            .is_some_and(|session| session.id.as_str() == session_id);
        if !still_current {
            return;
        }
        self.sidebar_file_changes = !clones_work;
        self.file_status.clear();
        self.file_diffs = FileDiffHandle::start(session_id.to_string(), filebase_dir, roots);
        if let Some(handle) = &self.file_diffs {
            handle.request_status();
        }
        if clones_work {
            self.request_clone_roots(session_id);
        }
    }

    /// Ask the daemon for the session's repo clones; its answer is applied by
    /// [`Self::poll_file_diffs`].
    fn request_clone_roots(&self, session_id: &str) {
        let Ok(client) = self.session_manager.daemon_handle() else {
            return;
        };
        let results = self.clone_roots.0.clone();
        let path = format!("/api/sessions/{session_id}/repo-clones");
        spawn(async move {
            match client
                .get::<Vec<may_client::repo_clone::CloneView>>(&path)
                .await
            {
                Ok(clones) => {
                    let specs = clones
                        .into_iter()
                        .map(|clone| {
                            let label = if clone.local {
                                may_config::fs_utils::display_path(std::path::Path::new(
                                    &clone.source,
                                ))
                            } else {
                                clone.source.clone()
                            };
                            may_protocol::file_tracker::TrackedRootSpec::new(clone.path.into())
                                .label(format!("{label} (clone)"))
                        })
                        .collect();
                    let _ = results.send(specs).await;
                }
                Err(error) => tracing::warn!(%error, "failed to list session repo clones"),
            }
        })
        .detach();
    }

    /// Ask the diff worker to attribute pending file changes to
    /// `tool_call_id`.
    fn request_file_diff(&mut self, tool_call_id: &str) {
        self.ensure_file_diffs();
        if let Some(handle) = &self.file_diffs {
            handle.request_snapshot(tool_call_id);
        }
    }

    /// Record the current tree of every tracked root as the checkpoint
    /// for the prompt being dispatched — the state "before this prompt"
    /// that a conversation-and-code rewind restores.
    pub fn request_prompt_mark(&mut self, message_db_id: i64) {
        self.ensure_file_diffs();
        if let Some(handle) = &self.file_diffs {
            handle.request_mark(&format!("prompt:{message_db_id}"));
        }
    }

    /// Ask the diff worker to restore every tracked root to the tree
    /// recorded when the prompt's turn started — turn-granular rewind.
    pub fn request_prompt_rewind(&mut self, message_db_id: i64) {
        self.ensure_file_diffs();
        if let Some(handle) = &self.file_diffs {
            handle.request_rewind(&format!("prompt:{message_db_id}"));
        }
    }

    /// Open the rewind picker listing the session's user prompts.
    /// Returns `false` when there is nothing to rewind to.
    pub fn open_rewind_picker(&mut self) -> bool {
        let targets = if let Some(session) = self.session_manager.current() {
            let messages = session.history.messages();
            self.chat.sync_user_history_indices(messages);
            let persisted_users = messages
                .iter()
                .filter(|msg| msg.role == MessageRole::User)
                .count();
            let mut targets = self.chat.rewind_targets();
            targets.truncate(persisted_users);
            targets.retain(|target| {
                messages
                    .get(target.history_index)
                    .is_some_and(|msg| msg.role == MessageRole::User)
            });
            targets
        } else {
            self.chat.rewind_targets()
        };
        if targets.is_empty() {
            return false;
        }
        let selected = targets.len();
        self.mode = AppMode::Rewind(crate::state::RewindState {
            targets,
            // The trailing "(current)" entry is selected first.
            selected,
        });
        true
    }

    /// Begin tracking a workspace directory the user just granted access
    /// to. The baseline is taken at grant time, so only later writes are
    /// attributed to the agent.
    pub fn track_workspace_dir(&mut self, path: &std::path::Path) {
        self.ensure_file_diffs();
        if let Some(handle) = &self.file_diffs {
            handle.request_add_root(may_protocol::file_tracker::TrackedRootSpec::new(
                path.to_path_buf(),
            ));
        }
    }

    /// Apply finished file diffs and rewind results to their tool-call
    /// blocks. Called once per event-loop iteration; returns whether any
    /// outcome mutated visible state.
    pub fn poll_file_diffs(&mut self) -> bool {
        while let Ok(specs) = self.clone_roots.1.try_recv() {
            if let Some(handle) = &self.file_diffs {
                for spec in specs {
                    handle.request_add_root(spec);
                }
            }
        }
        let outcomes = match &self.file_diffs {
            Some(handle) => handle.drain(),
            None => return false,
        };
        if outcomes.is_empty() {
            return false;
        }
        let mut refresh_status = false;
        for outcome in outcomes {
            match outcome {
                super::file_diff::Outcome::Diff {
                    tool_call_id,
                    diffs,
                    final_snapshot,
                } => {
                    // A preview only applies while its call still runs — a
                    // late preview must not clobber the final snapshot.
                    if final_snapshot || self.chat.is_tool_running(&tool_call_id) {
                        self.chat.update_tool_diff(&tool_call_id, diffs);
                    }
                    refresh_status = true;
                }
                super::file_diff::Outcome::Rewound { diffs, .. } => {
                    self.apply_rewind_result(&diffs);
                    refresh_status = true;
                }
                super::file_diff::Outcome::Status { diffs } => {
                    self.file_status = diffs;
                }
            }
        }
        if refresh_status && let Some(handle) = &self.file_diffs {
            // Repo clones created since the last refresh join tracking;
            // the worker dedupes roots it already covers.
            self.request_clone_roots(handle.session_id());
            handle.request_status();
        }
        true
    }

    /// Show the result of a completed code rewind in the chat stream.
    fn apply_rewind_result(&mut self, diffs: &[may_protocol::file_tracker::RootDiff]) {
        if diffs.is_empty() {
            self.chat.push_notice(
                "Rewind: files unchanged — no code checkpoint applies or files already match",
            );
            return;
        }
        let files: usize = diffs.iter().map(|d| d.changes.len()).sum();
        let additions: usize = diffs.iter().map(|d| d.additions).sum();
        let deletions: usize = diffs.iter().map(|d| d.deletions).sum();
        self.chat.push_notice(&format!(
            "⏪ restored {files} file{} (+{additions} −{deletions})",
            if files == 1 { "" } else { "s" },
        ));
    }

    /// Re-fetch the session's background jobs from the registry.
    pub fn refresh_jobs(&mut self) {
        let Some(background) = self.background.clone() else {
            return;
        };
        let tx = self.event_tx.clone();
        spawn(async move {
            match background.full_snapshot().await {
                Ok(snapshot) => {
                    let pipelines = snapshot.pipelines.clone();
                    let (jobs, subagents) = snapshot.into_parts();
                    let _ = tx
                        .send(AppEvent::BackgroundLoaded {
                            jobs,
                            subagents,
                            pipelines,
                        })
                        .await;
                }
                Err(error) => tracing::debug!(%error, "failed to load background jobs"),
            }
        })
        .detach();
    }

    /// Cancel one subagent run; the daemon matches it to the `subagent`
    /// command's own registry.
    pub fn cancel_subagent(&mut self, run: &may_client::subagent_tracker::SubagentRunSnapshot) {
        let Some(background) = self.background.clone() else {
            self.set_status(format!("No live registry entry for subagent {}", run.agent));
            return;
        };
        self.set_status(format!("Stopping subagent {}…", run.agent));
        let (run_id, agent) = (run.run_id, run.agent.clone());
        let tx = self.event_tx.clone();
        spawn(async move {
            let stopped = background.cancel(run_id).await.unwrap_or(0);
            if stopped == 0 {
                let _ = tx
                    .send(AppEvent::Status(format!(
                        "No live registry entry for subagent {agent}"
                    )))
                    .await;
            }
        })
        .detach();
    }

    /// Stops every subagent run of the session; `false` when none runs.
    pub fn cancel_all_subagents(&mut self) -> bool {
        let Some(background) = self.background.clone() else {
            return false;
        };
        let count = self.subagents.len();
        if count == 0 {
            return false;
        }
        self.set_status(format!(
            "Stopping {count} subagent{} — Esc again to abort turn",
            if count == 1 { "" } else { "s" }
        ));
        spawn(async move {
            if let Err(error) = background.cancel_all().await {
                tracing::warn!(%error, "failed to stop subagents");
            }
        })
        .detach();
        true
    }

    /// Kill a background job by pid, then refresh the panel.
    pub fn kill_job(&mut self, pid: u32) {
        let Some(background) = self.background.clone() else {
            return;
        };
        let tx = self.event_tx.clone();
        spawn(async move {
            let ok = background.kill(pid).await.unwrap_or(false);
            let _ = tx.send(AppEvent::JobKilled { pid, ok }).await;
            if let Ok(snapshot) = background.full_snapshot().await {
                let pipelines = snapshot.pipelines.clone();
                let (jobs, subagents) = snapshot.into_parts();
                let _ = tx
                    .send(AppEvent::BackgroundLoaded {
                        jobs,
                        subagents,
                        pipelines,
                    })
                    .await;
            }
        })
        .detach();
    }

    /// Open the `/btw` side-question overlay.
    pub fn open_btw(&mut self) {
        if self.btw_daemon.is_none() {
            self.chat
                .push_notice("No model available for /btw — start a session first");
            return;
        }
        self.mode = AppMode::Btw(super::state::BtwState::default());
    }

    /// Submit the question typed in the `/btw` overlay. Streams the answer
    /// back through [`AppEvent`]s; nothing touches the conversation history.
    pub fn submit_btw(&mut self) {
        let AppMode::Btw(state) = &self.mode else {
            return;
        };
        let question = state.input.trim().to_string();
        if question.is_empty() || state.loading {
            return;
        }
        let messages = self.btw_messages(&question);
        let tx = self.event_tx.clone();
        let (Some(client), Some(session)) = (
            self.btw_daemon.clone(),
            self.session_manager
                .current()
                .filter(|session| session.persisted),
        ) else {
            return;
        };
        let path = may_client::client::session_path(session.id.as_str(), "/actions/btw");
        if let AppMode::Btw(state) = &mut self.mode {
            state.loading = true;
        }
        spawn(async move {
            let answer: Result<may_client::daemon::types::BtwResponse, _> = client
                .post(&path, &may_client::daemon::types::BtwRequest { messages })
                .await;
            match answer {
                Ok(answer) => {
                    if tx.send(AppEvent::BtwDelta(answer.answer)).await.is_ok() {
                        let _ = tx.send(AppEvent::BtwFinished).await;
                    }
                }
                Err(error) => {
                    let _ = tx.send(AppEvent::BtwFailed(error.to_string())).await;
                }
            }
        })
        .detach();
    }

    /// Open the `/progress` overlay and ask the daemon for the remaining
    /// work. The request runs on the side: nothing touches the conversation.
    pub fn open_progress(&mut self) {
        let (Some(client), Some(session)) = (
            self.btw_daemon.clone(),
            self.session_manager
                .current()
                .filter(|session| session.persisted),
        ) else {
            self.chat
                .push_notice("No model available for /progress — start a session first");
            return;
        };
        let path = may_client::client::session_path(session.id.as_str(), "/actions/progress");
        self.mode = AppMode::Progress(super::state::ProgressState {
            loading: true,
            ..super::state::ProgressState::default()
        });
        let tx = self.event_tx.clone();
        spawn(async move {
            let report: Result<may_protocol::progress::ProgressReport, _> =
                client.post(&path, &serde_json::json!({})).await;
            let event = match report {
                Ok(report) => AppEvent::ProgressLoaded(report),
                Err(error) => AppEvent::ProgressFailed(error.to_string()),
            };
            let _ = tx.send(event).await;
        })
        .detach();
    }

    /// System prompt for `/btw`: answer once, no tools, no side effects.
    const BTW_SYSTEM: &'static str = include_str!("../../../templates/btw_system.txt");

    /// Chat elements the `/btw` request sees, oldest first. Bounded to the
    /// most recent entries so the overlay stays cheap on long sessions.
    const BTW_CONTEXT_ELEMENTS: usize = 24;

    /// Build the `/btw` request: system contract, recent chat as context,
    /// then the question itself.
    fn btw_messages(&self, question: &str) -> Vec<may_client::daemon::types::BtwMessage> {
        use askama::Template as _;

        use super::ui::chat::{ChatElement, ToolDisplay};

        let mut messages = vec![btw_message("system", Self::BTW_SYSTEM)];
        for element in self
            .chat
            .elements()
            .iter()
            .rev()
            .take(Self::BTW_CONTEXT_ELEMENTS)
        {
            let message = match element {
                ChatElement::UserMessage { content, .. } => Some(btw_message("user", content)),
                ChatElement::AssistantText { content, .. } => {
                    (!content.is_empty()).then(|| btw_message("assistant", content))
                }
                ChatElement::ToolCall { display, .. } => {
                    let summary = match display {
                        ToolDisplay::Terminal {
                            description,
                            command,
                            output,
                            ..
                        } => BtwTerminalCall {
                            description,
                            command,
                            output_tail: btw_output_tail(output.as_ref()),
                        }
                        .render()
                        .expect("the btw terminal call template renders"),
                        ToolDisplay::Action {
                            chip,
                            summary,
                            output,
                            ..
                        } => BtwActionCall {
                            chip,
                            summary,
                            output_tail: btw_output_tail(output.as_ref()),
                        }
                        .render()
                        .expect("the btw action call template renders"),
                        ToolDisplay::Builtin { tool, detail, .. } => {
                            format!("hosted tool {tool}: {detail}")
                        }
                    };
                    Some(btw_message("assistant", summary))
                }
                _ => None,
            };
            if let Some(message) = message {
                messages.push(message);
            }
        }
        // History was gathered newest-first; flip it back to chronological.
        let (system, history) = messages.split_first().expect("system message present");
        let mut ordered = vec![system.clone()];
        ordered.extend(history.iter().rev().cloned());
        ordered.push(btw_message("user", question));
        ordered
    }

    /// The subagent run `run_id`, while it runs.
    fn subagent(&self, run_id: u64) -> Option<may_client::subagent_tracker::SubagentRunSnapshot> {
        self.subagents
            .iter()
            .find(|run| run.run_id == run_id)
            .cloned()
    }

    /// Open the `/bot` resident May Bot overlay.
    pub fn open_bots(&mut self) {
        let state = crate::state::BotsState {
            loading: true,
            ..Default::default()
        };
        self.mode = AppMode::Bots(state);
        self.refresh_bots();
    }

    /// Reloads the list of resident May Bots from the daemon.
    pub fn refresh_bots(&self) {
        let Some(client) = self.btw_daemon.clone() else {
            return;
        };
        let tx = self.event_tx.clone();
        spawn(async move {
            let res = client.list_bots().await.map_err(|e| e.to_string());
            let _ = tx.send(AppEvent::BotsLoaded(res)).await;
        })
        .detach();
    }

    /// Loads messages, trace, approvals, and memory for `bot_id`.
    pub fn refresh_bot_details(&self, bot_id: String) {
        let Some(client) = self.btw_daemon.clone() else {
            return;
        };
        let tx = self.event_tx.clone();
        spawn(async move {
            let messages = client.list_bot_messages(&bot_id).await.unwrap_or_default();
            let trace = client.list_bot_trace(&bot_id).await.unwrap_or_default();
            let approvals = client.list_bot_approvals(&bot_id).await.unwrap_or_default();
            let memory_tree = client.get_bot_memory(&bot_id).await.ok();
            let memory_commits = client
                .get_bot_memory_history(&bot_id)
                .await
                .unwrap_or_default();
            let _ = tx
                .send(AppEvent::BotDetailsLoaded {
                    bot_id,
                    messages,
                    trace,
                    approvals,
                    memory_tree,
                    memory_commits,
                })
                .await;
        })
        .detach();
    }

    /// Creates a new resident bot named `name` via the daemon.
    pub fn create_bot_named(&self, name: String) {
        let Some(client) = self.btw_daemon.clone() else {
            return;
        };
        let tx = self.event_tx.clone();
        spawn(async move {
            let req = may_protocol::bot::CreateBotRequest {
                name,
                persona: None,
                model: None,
                profile_id: None,
                enabled: true,
                approval_policy: may_protocol::bot::BotApprovalPolicy::default(),
            };
            if let Err(err) = client.create_bot(&req).await {
                let _ = tx.send(AppEvent::BotsLoaded(Err(err.to_string()))).await;
                return;
            }
            let res = client.list_bots().await.map_err(|e| e.to_string());
            let _ = tx.send(AppEvent::BotsLoaded(res)).await;
        })
        .detach();
    }

    /// Sends a user message to `bot_id`.
    pub fn send_bot_chat_message(&self, bot_id: String, content: String) {
        let Some(client) = self.btw_daemon.clone() else {
            return;
        };
        let tx = self.event_tx.clone();
        spawn(async move {
            if client.send_bot_message(&bot_id, &content).await.is_ok() {
                let messages = client.list_bot_messages(&bot_id).await.unwrap_or_default();
                let trace = client.list_bot_trace(&bot_id).await.unwrap_or_default();
                let approvals = client.list_bot_approvals(&bot_id).await.unwrap_or_default();
                let memory_tree = client.get_bot_memory(&bot_id).await.ok();
                let memory_commits = client
                    .get_bot_memory_history(&bot_id)
                    .await
                    .unwrap_or_default();
                let _ = tx
                    .send(AppEvent::BotDetailsLoaded {
                        bot_id,
                        messages,
                        trace,
                        approvals,
                        memory_tree,
                        memory_commits,
                    })
                    .await;
            }
        })
        .detach();
    }

    /// Approves or denies an escalated bot approval request.
    pub fn resolve_bot_approval_request(&self, bot_id: String, request_id: String, approved: bool) {
        let Some(client) = self.btw_daemon.clone() else {
            return;
        };
        let tx = self.event_tx.clone();
        spawn(async move {
            let reason = (!approved).then(|| "Denied from TUI".to_string());
            let _ = client
                .resolve_bot_approval(&bot_id, &request_id, approved, reason)
                .await;
            let messages = client.list_bot_messages(&bot_id).await.unwrap_or_default();
            let trace = client.list_bot_trace(&bot_id).await.unwrap_or_default();
            let approvals = client.list_bot_approvals(&bot_id).await.unwrap_or_default();
            let memory_tree = client.get_bot_memory(&bot_id).await.ok();
            let memory_commits = client
                .get_bot_memory_history(&bot_id)
                .await
                .unwrap_or_default();
            let _ = tx
                .send(AppEvent::BotDetailsLoaded {
                    bot_id,
                    messages,
                    trace,
                    approvals,
                    memory_tree,
                    memory_commits,
                })
                .await;
        })
        .detach();
    }

    /// Open the jobs/subagents panel.
    pub fn open_jobs(&mut self) {
        if self.background.is_none() {
            self.chat
                .push_error("No active session — jobs list unavailable");
            return;
        }
        self.mode = AppMode::Jobs;
        self.jobs_selected = 0;
        self.refresh_jobs();
    }

    /// Poll live output and file-diff previews for running terminal calls —
    /// the streaming half of tool-call rendering. Runs on each tick while
    /// the agent processes.
    pub fn poll_live_output(&mut self) {
        // Drop bindings whose call left the Running state (end, failure,
        // interrupt); the remaining reads still refresh on status.
        self.live_reads
            .retain(|call_id, _| self.chat.is_tool_running(call_id));

        if let Some(background) = self.background.clone() {
            // Bind each unbound running call to the newest unbound running
            // job executing the same script. Two concurrent calls with an
            // identical script bind in order of `started_at`.
            let mut bound: std::collections::HashSet<u32> =
                self.live_reads.values().map(|read| read.pid).collect();
            for (call_id, command) in self.chat.running_terminal_calls() {
                if self.live_reads.contains_key(&call_id) {
                    continue;
                }
                let job = self
                    .jobs
                    .iter()
                    .filter(|job| {
                        matches!(job.status, aither_sandbox::JobStatus::Running)
                            && job.script.trim() == command.trim()
                            && !bound.contains(&job.pid)
                    })
                    .max_by_key(|job| job.started_at);
                if let Some(job) = job {
                    bound.insert(job.pid);
                    self.live_reads.insert(
                        call_id,
                        LiveRead {
                            pid: job.pid,
                            cursor: 0,
                            pending: Vec::new(),
                        },
                    );
                }
            }

            // Reads cross the daemon's socket; a few a second keep the
            // output live, guarded against overlapping requests under load.
            let read_due = self
                .live_output_read_at
                .is_none_or(|at| at.elapsed() >= LIVE_OUTPUT_READ_INTERVAL);
            if !self.live_reads.is_empty()
                && read_due
                && self
                    .live_reads_in_flight
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                self.live_output_read_at = Some(std::time::Instant::now());
                let guard = InFlightReset(std::sync::Arc::clone(&self.live_reads_in_flight));
                let tx = self.event_tx.clone();
                let reads: Vec<(String, u32, usize)> = self
                    .live_reads
                    .iter()
                    .map(|(call_id, read)| (call_id.clone(), read.pid, read.cursor))
                    .collect();
                spawn(async move {
                    let _guard = guard;
                    let mut deltas = Vec::with_capacity(reads.len());
                    for (call_id, pid, cursor) in reads {
                        if let Ok(delta) = background.read(pid, cursor).await {
                            let status: aither_sandbox::JobStatus = delta.status.into();
                            if !delta.bytes.is_empty()
                                || delta.cursor != cursor
                                || !matches!(status, aither_sandbox::JobStatus::Running)
                            {
                                deltas.push(super::event::TerminalOutputDelta {
                                    call_id,
                                    cursor: delta.cursor,
                                    bytes: delta.bytes,
                                    status,
                                });
                            }
                        }
                    }
                    if !deltas.is_empty() {
                        let _ = tx.send(AppEvent::TerminalOutputs(deltas)).await;
                    }
                })
                .detach();
            }
        }

        // Live file-diff previews at ~1s cadence while calls run.
        if self
            .diff_preview_at
            .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(1))
        {
            self.ensure_file_diffs();
            if let Some(handle) = &self.file_diffs {
                for (call_id, _) in self.chat.running_terminal_calls() {
                    handle.request_preview(&call_id);
                }
            }
            self.diff_preview_at = Some(std::time::Instant::now());
        }
        self.poll_pipeline_stages();
    }

    /// Poll incremental UI-colored output for active pipeline stages, throttled
    /// and guarded so overlapping unix-socket GETs never pile up on 50 ms ticks.
    pub fn poll_pipeline_stages(&mut self) {
        if self.pipeline_stage_poll_in_flight.load(Ordering::Acquire) {
            return;
        }
        if self
            .pipeline_stage_poll_at
            .is_some_and(|at| at.elapsed() < PIPELINE_STAGE_POLL_INTERVAL)
        {
            return;
        }
        let Some(background) = self.background.clone() else {
            return;
        };
        let reads = self.chat.active_pipeline_reads();
        if reads.is_empty() {
            return;
        }
        if self
            .pipeline_stage_poll_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        self.pipeline_stage_poll_at = Some(std::time::Instant::now());
        let guard = InFlightReset(std::sync::Arc::clone(&self.pipeline_stage_poll_in_flight));
        let tx = self.event_tx.clone();
        spawn(async move {
            let _guard = guard;
            let mut deltas = Vec::with_capacity(reads.len());
            for req in reads {
                if let Ok(delta) = background
                    .read_stage(req.pid, Some(req.launch_id), req.step, req.cursor)
                    .await
                    && (!delta.bytes.is_empty() || delta.cursor != req.cursor)
                {
                    deltas.push(super::event::PipelineStageOutputDelta {
                        call_id: req.call_id,
                        launch_id: req.launch_id,
                        step: req.step,
                        cursor: delta.cursor,
                        bytes: delta.bytes,
                    });
                }
            }
            if !deltas.is_empty() {
                let _ = tx.send(AppEvent::PipelineStageOutputs(deltas)).await;
            }
        })
        .detach();
    }

    /// Fetch colored output for one clicked retained pipeline stage.
    pub(super) fn fetch_pipeline_stage(&self, req: super::ui::chat::StageFetchRequest) {
        let Some(background) = self.background.clone() else {
            return;
        };
        let tx = self.event_tx.clone();
        spawn(async move {
            if let Ok(delta) = background
                .read_stage(req.pid, Some(req.launch_id), req.step, req.cursor)
                .await
                && (!delta.bytes.is_empty() || delta.cursor != req.cursor)
            {
                let _ = tx
                    .send(AppEvent::PipelineStageOutputs(vec![
                        super::event::PipelineStageOutputDelta {
                            call_id: req.call_id,
                            launch_id: req.launch_id,
                            step: req.step,
                            cursor: delta.cursor,
                            bytes: delta.bytes,
                        },
                    ]))
                    .await;
            }
        })
        .detach();
    }

    /// Open the detail view for one jobs-panel row.
    pub fn open_job_detail(&mut self, target: crate::state::JobDetailTarget) {
        let mut state = crate::state::JobDetailState::new(target);
        match target {
            crate::state::JobDetailTarget::Job(pid) => {
                state.job = self.jobs.iter().find(|job| job.pid == pid).cloned();
                state.finished = state.job.is_none();
            }
            crate::state::JobDetailTarget::Subagent(run_id) => {
                state.subagent = self.subagent(run_id);
                state.finished = state.subagent.is_none();
            }
        }
        self.mode = AppMode::JobDetail(state);
        self.refresh_job_detail();
    }

    /// Refresh the data behind an open `AppMode::JobDetail` view.
    ///
    /// `Job` targets fetch through the registry (async, lands via
    /// `AppEvent::JobDetailLoaded`); `Subagent` targets re-read the shared
    /// tracker synchronously.
    pub fn refresh_job_detail(&mut self) {
        let AppMode::JobDetail(state) = &mut self.mode else {
            return;
        };
        let target = state.target;
        match target {
            crate::state::JobDetailTarget::Job(pid) => {
                let Some(background) = self.background.clone() else {
                    state.finished = true;
                    return;
                };
                let tx = self.event_tx.clone();
                spawn(async move {
                    let (job, output) = background.job(pid).await.unwrap_or((None, None));
                    let _ = tx.send(AppEvent::JobDetailLoaded { job, output }).await;
                })
                .detach();
            }
            crate::state::JobDetailTarget::Subagent(run_id) => {
                match self
                    .subagents
                    .iter()
                    .find(|run| run.run_id == run_id)
                    .cloned()
                {
                    Some(snapshot) => {
                        state.subagent = Some(snapshot);
                        state.finished = false;
                    }
                    None => state.finished = true,
                }
            }
        }
        state.refreshed = Some(std::time::Instant::now());
    }

    /// Check if configuration is complete.
    pub fn is_configured(&self) -> bool {
        self.config.is_configured()
    }

    /// Request fetching an image from URL if not already cached or fetching.
    /// Returns true if the image is already cached.
    pub fn request_image(&mut self, url: &str) -> bool {
        // Already cached?
        if self.image_cache.contains_key(url) {
            return true;
        }
        // Already fetching or already failed?
        if self.image_fetching.contains(url) || self.image_failed.contains(url) {
            return false;
        }
        // Check if terminal supports images
        if self.image_support.is_none() {
            return false;
        }
        let targets = self.image_fetch_targets(url);
        self.spawn_image_fetch(url.to_string(), targets);
        false
    }

    /// Resolve an image reference to fetch candidates. Remote and absolute
    /// references map to themselves; a sandbox-relative path (for example
    /// `artifacts/x.png` from a tool result) is resolved against the session
    /// sandbox directory first, then the process working directory.
    fn image_fetch_targets(&self, url: &str) -> Vec<String> {
        if url.starts_with("http://")
            || url.starts_with("https://")
            || url.starts_with("file://")
            || std::path::Path::new(url).is_absolute()
        {
            return vec![url.to_string()];
        }
        let mut targets = Vec::with_capacity(2);
        if let Some(session) = self.session_manager.current() {
            targets.push(session.sandbox_dir.join(url).to_string_lossy().into_owned());
        }
        targets.push(url.to_string());
        targets
    }

    /// Spawn a background task trying each candidate target in order,
    /// decoding the fetched bytes into an [`ImageState`] off the render
    /// thread and reporting it under `key`.
    fn spawn_image_fetch(&mut self, key: String, targets: Vec<String>) {
        let Some(ref support) = self.image_support else {
            return;
        };
        self.image_fetching.insert(key.clone());
        let picker = support.picker().clone();
        let tx = self.event_tx.clone();
        let policy = self.config.preferences.network_policy.clone();
        tracing::debug!("Starting image fetch: {} (targets: {:?})", key, targets);
        spawn(async move {
            let mut data = None;
            for target in &targets {
                if let Some(bytes) =
                    Box::pin(super::ui::image::fetch_image_with_policy(target, &policy)).await
                {
                    data = Some(bytes);
                    break;
                }
            }
            if let Some(ref bytes) = data {
                tracing::debug!("Image fetch succeeded: {} ({} bytes)", key, bytes.len());
            } else {
                tracing::debug!("Image fetch returned None: {}", key);
            }
            let state = match data {
                Some(bytes) => {
                    unblock(move || super::ui::image::decode_image_state(&picker, &bytes)).await
                }
                None => None,
            };
            if let Err(e) = tx.send(AppEvent::ImageDecoded { key, state }).await {
                tracing::warn!("Failed to send ImageDecoded event: {}", e);
            }
        })
        .detach();
    }

    /// Decode image bytes into an [`ImageState`] on a worker thread and
    /// deliver it through the event channel under `key`. No-op when the
    /// terminal lacks graphics support, the key is already cached or in
    /// flight, or a previous attempt failed.
    fn spawn_image_decode(&mut self, key: String, data: Vec<u8>) {
        let Some(ref support) = self.image_support else {
            return;
        };
        if self.image_cache.contains_key(&key)
            || self.image_failed.contains(&key)
            || !self.image_fetching.insert(key.clone())
        {
            return;
        }
        let picker = support.picker().clone();
        let tx = self.event_tx.clone();
        spawn(async move {
            let state = unblock(move || super::ui::image::decode_image_state(&picker, &data)).await;
            if let Err(e) = tx.send(AppEvent::ImageDecoded { key, state }).await {
                tracing::warn!("Failed to send ImageDecoded event: {}", e);
            }
        })
        .detach();
    }

    /// Handle a finished image fetch/decode: cache the renderable state or
    /// mark the key failed so it is not retried.
    pub(super) fn handle_image_decoded(
        &mut self,
        key: String,
        state: Option<super::ui::image::ImageState>,
    ) {
        self.image_fetching.remove(&key);
        if let Some(state) = state {
            tracing::debug!("Image decoded: {}", key);
            self.image_cache.insert(key, state);
        } else {
            tracing::debug!("Image fetch/decode failed for {}", key);
            self.image_failed.insert(key);
        }
    }

    /// Restore an iTerm2/Sixel/halfblocks protocol that finished its
    /// `resize_encode` off the draw path. A stale encode — the entry was
    /// re-fetched or the session changed meanwhile — is dropped.
    pub(super) fn handle_image_encoded(
        &mut self,
        key: String,
        proto: super::ui::image::EncodedProtocol,
    ) {
        let proto = proto.0;
        match self.image_cache.entry(key) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if matches!(entry.get().proto, super::ui::image::ImageProtocol::Encoding) {
                    entry.get_mut().proto = super::ui::image::ImageProtocol::Other(proto);
                }
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(super::ui::image::ImageState {
                    proto: super::ui::image::ImageProtocol::Other(proto),
                });
            }
        }
    }

    /// Decode a tool-produced image into the cache (or queue its fetch) and
    /// return the [`ToolCallImage`] to attach to the call's display info.
    fn install_tool_image(
        &mut self,
        tool_call_id: &str,
        image: super::agent_event_adapter::ToolImage,
    ) -> Option<super::ui::chat::ToolCallImage> {
        use super::agent_event_adapter::ToolImage as Kind;
        self.image_support.as_ref()?;
        let key = format!("tool-image:{tool_call_id}");
        match image {
            Kind::Bytes(bytes) => {
                self.spawn_image_decode(key.clone(), bytes);
                Some(super::ui::chat::ToolCallImage {
                    key,
                    label: "image".to_string(),
                    path: String::new(),
                })
            }
            Kind::Stored { url, path } => {
                let label = std::path::Path::new(if path.is_empty() { &url } else { &path })
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("image")
                    .to_string();
                let caption_path = if path.is_empty() {
                    url.clone()
                } else {
                    path.clone()
                };
                let mut targets = if url.is_empty() {
                    Vec::new()
                } else {
                    self.image_fetch_targets(&url)
                };
                if !path.is_empty() {
                    targets.push(path);
                }
                if targets.is_empty() {
                    return None;
                }
                self.spawn_image_fetch(key.clone(), targets);
                Some(super::ui::chat::ToolCallImage {
                    key,
                    label,
                    path: caption_path,
                })
            }
        }
    }

    /// Resolve a background job PID into a user-facing label: the job's
    /// script when the registry knows it, else the description (or command)
    /// of the call whose output introduced the PID.
    fn resolve_job_label(&self, pid: Option<u32>) -> Option<String> {
        use super::ui::chat::ChatElement;
        let pid = pid?;
        if let Some(job) = self.jobs.iter().find(|job| job.pid == pid) {
            return job.script.lines().next().map(str::to_string);
        }
        let needle = format!("PID {pid}");
        self.chat.elements().iter().find_map(|element| {
            let ChatElement::ToolCall {
                display:
                    ToolDisplay::Terminal {
                        description,
                        command,
                        output,
                        ..
                    },
                ..
            } = element
            else {
                return None;
            };
            let info = output.as_ref()?;
            info.output.contains(&needle).then(|| {
                if description.is_empty() {
                    command.lines().next().unwrap_or_default().to_string()
                } else {
                    description.clone()
                }
            })
        })
    }

    /// Recover an image produced by the `imagine` command: it writes into
    /// the session artifacts dir and replies with a bare relative path.
    fn imagine_result_image(
        &self,
        tool_call_id: &str,
        output: &str,
    ) -> Option<super::agent_event_adapter::ToolImage> {
        let Some(ToolDisplay::Terminal { command, .. }) = self.chat.get_tool(tool_call_id) else {
            return None;
        };
        if command.split_whitespace().next() != Some("imagine") {
            return None;
        }
        let trimmed = output.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
            return None;
        }
        let is_image = mime_guess::from_path(trimmed)
            .first()
            .is_some_and(|mime| mime.type_() == mime::IMAGE);
        if !is_image {
            return None;
        }
        Some(super::agent_event_adapter::ToolImage::Stored {
            url: trimmed.to_string(),
            path: trimmed.to_string(),
        })
    }

    /// Check if terminal supports image rendering.
    pub const fn supports_images(&self) -> bool {
        self.image_support.is_some()
    }

    /// Get cached image state for a URL.
    pub fn get_cached_image(&self, url: &str) -> Option<&super::ui::image::ImageState> {
        self.image_cache.get(url)
    }

    /// Scan chat content for images and request fetches for any not yet cached.
    /// Also decodes in-hand attachment bytes — pending paste previews and
    /// user-message images — into the cache.
    pub fn scan_and_fetch_images(&mut self) {
        use super::ui::chat::ChatElement;

        // Markdown image references of the laid-out transcript (last
        // frame's layout; a new reference is fetched one frame later). The
        // layout already parsed them, so nothing is re-parsed here.
        let urls: Vec<String> = self
            .chat_layout
            .markdown_image_keys()
            .filter(|key| {
                !self.image_cache.contains_key(*key)
                    && !self.image_failed.contains(*key)
                    && !self.image_fetching.contains(*key)
            })
            .map(str::to_string)
            .collect();

        for url in urls {
            self.request_image(&url);
        }

        // Seed the cache directly from attachment bytes already in hand —
        // pending paste attachments and image attachments on user messages.
        let mut seeds: Vec<(String, Vec<u8>)> = Vec::new();
        for attachment in
            self.attachments
                .iter()
                .chain(
                    self.chat
                        .active_elements()
                        .iter()
                        .flat_map(|elem| match elem {
                            ChatElement::UserMessage { attachments, .. } => attachments.as_slice(),
                            _ => &[],
                        }),
                )
        {
            if let Attachment::Image { path, data } = attachment {
                let key = path.display().to_string();
                if !self.image_cache.contains_key(&key)
                    && !self.image_failed.contains(&key)
                    && !self.image_fetching.contains(&key)
                {
                    seeds.push((key, data.clone()));
                }
            }
        }
        for (key, data) in seeds {
            self.spawn_image_decode(key, data);
        }
    }

    /// Resolve persisted attachments for every user message in `messages`
    /// concurrently, suitable for calling off the UI event loop.
    async fn restore_history_attachments(
        daemon: Option<may_client::client::DaemonClient>,
        messages: &[ChatMessage],
    ) -> Vec<(usize, Vec<Attachment>)> {
        let mut out = Vec::new();
        for (history_index, msg) in messages.iter().enumerate() {
            if msg.role != MessageRole::User || msg.attachments.is_empty() {
                continue;
            }
            let restored = futures_util::future::join_all(msg.attachments.iter().map(|att| {
                let daemon = daemon.clone();
                async move {
                    super::runtime::tui_attachment_from_persisted(daemon.as_ref(), att.clone())
                        .await
                        .map_err(|error| (att.name.clone(), error))
                }
            }))
            .await;
            let mut attachments = Vec::with_capacity(restored.len());
            for result in restored {
                match result {
                    Ok(attachment) => attachments.push(attachment),
                    Err((name, error)) => {
                        tracing::warn!("failed to restore attachment {name}: {error}");
                        attachments.push(Attachment::FileReference {
                            path: PathBuf::from(&name),
                        });
                    }
                }
            }
            out.push((history_index, attachments));
        }
        out
    }

    /// Rebuilds the chat view from `messages` the way the live turns built
    /// it: tool calls replay from their stored lifecycle rows, and every
    /// finished turn folds into its "Worked for" row. The last turn folds
    /// only when its reply is stored; until then it may still be running.
    async fn render_history(&mut self, messages: &[ChatMessage]) {
        let daemon = self.session_manager.daemon_handle().ok();
        let restored = Self::restore_history_attachments(daemon, messages).await;
        self.render_history_with_attachments(messages, restored);
    }

    /// Synchronous counterpart to [`Self::render_history`] taking already
    /// restored user-message attachments.
    fn render_history_with_attachments(
        &mut self,
        messages: &[ChatMessage],
        restored: Vec<(usize, Vec<Attachment>)>,
    ) {
        let mut attachments_by_index: std::collections::HashMap<usize, Vec<Attachment>> =
            restored.into_iter().collect();
        self.chat = ChatStream::successor_of(&self.chat).with_tunnel_base(tunnel_base(
            &self.config,
            self.daemon_addr.as_deref(),
            self.session_manager.current().map(|session| &session.id),
        ));
        self.chat.push_welcome(self.cwd_label());
        let mut turn = HistoryTurn::default();
        for (history_index, msg) in messages.iter().enumerate() {
            if msg.role == MessageRole::User {
                self.fold_history_turn(&turn);
                turn = HistoryTurn::default();
            }
            turn.note(msg);
            match msg.role {
                MessageRole::User => {
                    let attachments = attachments_by_index
                        .remove(&history_index)
                        .unwrap_or_default();
                    self.chat
                        .push_user(&msg.content, attachments, history_index);
                }
                MessageRole::Assistant => {
                    self.chat.push_text(&msg.content);
                    self.chat.end_text();
                    if let Some(translation) = &msg.translation {
                        self.chat
                            .set_translation(translation.text.clone(), &translation.language);
                    }
                }
                MessageRole::Tool => {
                    match serde_json::from_str::<may_protocol::session_messages::ToolEventRecord>(
                        &msg.content,
                    ) {
                        Ok(may_protocol::session_messages::ToolEventRecord::Start {
                            id,
                            name,
                            arguments,
                            ..
                        }) => {
                            // A stored call carries the arguments schema of
                            // the build that ran it, so it is read field by
                            // field rather than against today's schema.
                            self.show_tool_start(
                                id.clone(),
                                parse_tool_start_partial(&name, &arguments),
                            );
                            // The daemon read the script when it served the
                            // history; the client does not parse it again.
                            if let Some(reading) = msg.reading.clone() {
                                self.chat.set_tool_reading(&id, reading);
                            }
                            if msg.card.is_some() {
                                self.chat.set_tool_card(&id, msg.card.clone());
                            }
                        }
                        Ok(may_protocol::session_messages::ToolEventRecord::End {
                            id,
                            result,
                            refused,
                            ..
                        }) => {
                            self.show_tool_end(&id, &result);
                            if refused {
                                self.chat.set_tool_refused(&id);
                            }
                        }
                        Ok(may_protocol::session_messages::ToolEventRecord::Stopped {
                            id, ..
                        }) => {
                            self.show_tool_end(
                                &id,
                                &may_protocol::session_messages::ToolEventRecord::stopped_result(),
                            );
                        }
                        Err(error) => {
                            tracing::warn!(%error, row = ?msg.id, "unreadable tool row in history");
                        }
                    }
                }
                MessageRole::Recap => {
                    if let Ok(record) =
                        serde_json::from_str::<may_protocol::recap::RecapRecord>(&msg.content)
                    {
                        self.chat.push_recap(&record.summary, record.next_action);
                    }
                }
                MessageRole::TurnEnd => {
                    if let Ok(record) = serde_json::from_str::<
                        may_protocol::session_messages::TurnEndRecord,
                    >(&msg.content)
                    {
                        use may_protocol::session_messages::TurnEndKind;
                        match record.kind {
                            // The same settlement the live interruption
                            // performs: calls close and the notice says the
                            // turn stopped, so a reload shows what the user
                            // saw.
                            TurnEndKind::Interrupted => self.chat.interrupt_turn(),
                            TurnEndKind::DaemonExit => {
                                self.chat.finish_running_calls();
                                self.chat
                                    .push_notice("The daemon stopped before this turn finished.");
                            }
                            TurnEndKind::Failed => {
                                if let Some(detail) = record.detail.as_deref() {
                                    self.chat.push_error(detail);
                                }
                            }
                            TurnEndKind::Completed | TurnEndKind::Paused => {}
                        }
                        turn.end = Some(record.kind);
                    }
                }
                _ => {}
            }
        }
        if turn.end.is_some() || turn.replied {
            self.fold_history_turn(&turn);
        }
    }

    /// Settle the finished turn `turn` of a history rebuild, as
    /// `finish_agent_task` settles a live one when its run ends: a turn
    /// that ended on its own folds behind its "Worked for" row; one the
    /// user or the daemon stopped leaves its work visible.
    fn fold_history_turn(&mut self, turn: &HistoryTurn) {
        use may_protocol::session_messages::TurnEndKind;
        self.chat.finish_running_calls();
        let end = match turn.end {
            Some(TurnEndKind::Interrupted | TurnEndKind::DaemonExit) => TurnEnd::Interrupted,
            _ => TurnEnd::Finished,
        };
        self.chat.finish_turn_work(end, turn.seconds());
    }

    /// Re-reads the current session from the daemon off the UI event loop and
    /// delivers [`AppEvent::HistoryReloaded`] to rebuild the chat view while
    /// keeping what the user is typing.
    pub fn spawn_reload_chat(&self) {
        let Some(session_id) = self
            .session_manager
            .current()
            .map(|session| session.id.as_str().to_string())
        else {
            return;
        };
        let Ok(daemon) = self.session_manager.daemon_handle() else {
            return;
        };
        let tx = self.event_tx.clone();
        spawn(async move {
            match daemon.get_transcript(&session_id).await {
                Ok(transcript) => {
                    let messages =
                        may_client::session::chat_messages_from_transcript(&transcript.entries);
                    let attachments =
                        Self::restore_history_attachments(Some(daemon), &messages).await;
                    let _ = tx
                        .send(AppEvent::HistoryReloaded {
                            session_id,
                            messages,
                            attachments,
                        })
                        .await;
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to reload the session history");
                }
            }
        })
        .detach();
    }

    /// Apply a background history sync (after a finished turn) when the
    /// session is still active.
    pub(crate) fn apply_synced_history(&mut self, session_id: &str, messages: Vec<ChatMessage>) {
        if let Some(session) = self.session_manager.current_mut()
            && session.id.as_str() == session_id
        {
            *session.history.messages_mut() = messages;
            self.chat
                .sync_user_history_indices(session.history.messages());
        }
    }

    /// Apply a background full history reload when the session is still active.
    pub(crate) fn apply_reloaded_history(
        &mut self,
        session_id: &str,
        messages: Vec<ChatMessage>,
        attachments: Vec<(usize, Vec<Attachment>)>,
    ) {
        let Some(session) = self.session_manager.current_mut() else {
            return;
        };
        if session.id.as_str() != session_id {
            return;
        }
        *session.history.messages_mut() = messages;
        let messages = session.history.messages().to_vec();
        self.render_history_with_attachments(&messages, attachments);
        self.scroll = usize::MAX;
    }

    /// Re-reads the current session from the database and rebuilds the chat
    /// view, keeping what the user is typing: a turn another client or the
    /// daemon's queue ran wrote rows this view has not seen.
    pub async fn reload_chat(&mut self) {
        if let Err(error) = self.session_manager.refresh_history().await {
            tracing::warn!(%error, "failed to reload the session history");
            return;
        }
        let messages = self
            .session_manager
            .current()
            .map_or_default(|session| session.history.messages().to_vec());
        self.render_history(&messages).await;
        self.scroll = usize::MAX;
    }

    /// Initialize for a session (sets up image manager and status).
    ///
    /// Takes the session ID and a slice of messages to avoid borrow conflicts
    /// with the session manager.
    ///
    /// # Panics
    ///
    /// Panics if the session manager has no current session while a session is
    /// being initialized.
    pub async fn init_session(&mut self, session_id: &SessionId, messages: &[ChatMessage]) {
        // Reset per-session UI state so /new starts from a clean screen in inline viewport mode.
        self.input.clear();
        self.cursor = 0;
        self.attachments.clear();
        self.completion.cancel();
        self.queue = MessageQueue::new();
        self.status = None;
        self.processing = false;
        self.selected_tool = None;
        self.selected_tool_index = 0;
        self.tool_detail_scroll = 0;
        self.quit_pending = false;
        self.thinking_start = None;
        self.content_height.store(0, Ordering::Relaxed);
        self.view_height.store(0, Ordering::Relaxed);
        self.selection = None;
        self.chat_layout = super::ui::chat_layout::ChatLayout::default();
        self.jobs.clear();
        self.jobs_selected = 0;
        let execution_mode = self
            .session_manager
            .current()
            .filter(|session| !session.persisted)
            .map_or_default(|session| {
                session
                    .execution_mode
                    .clone()
                    .unwrap_or_else(|| self.config.experimental.default_execution_mode())
            });
        self.session_runtime = may_client::client::SessionRuntimeSnapshot {
            execution_mode,
            ..may_client::client::SessionRuntimeSnapshot::default()
        };
        self.image_cache.clear();
        self.image_fetching.clear();
        self.image_failed.clear();
        self.background = None;
        self.subagents.clear();
        self.live_output_read_at = None;
        self.pipeline_stage_poll_at = None;
        self.pending_reasoning.clear();
        self.reasoning_flushed_at = None;
        self.live_reads.clear();
        self.pending_tool_calls.clear();
        self.hosted_tool_calls.clear();
        self.diff_preview_at = None;

        // Load chat history into display
        self.render_history(messages).await;

        let session_dir = self.session_manager.current().map_or_else(
            || {
                panic!(
                    "current session missing while initializing session {}",
                    session_id.as_str()
                )
            },
            |session| session.sandbox_dir.clone(),
        );
        self.image_manager = Some(ImageManager::new(&session_dir));
        self.text_manager = Some(TextManager::new(&session_dir));
        self.spawn_refresh_todos();

        // Reset usage tracking for new session
        self.usage = None;

        // The daemon sends the window with the session's next usage.
        self.context_window = None;
        self.compaction.cancel();
    }

    /// Handle an event. Returns Some(message) if user wants to send a message.
    ///
    /// # Errors
    ///
    /// Returns [`TuiError`] when a reducer action fails, such as copying the
    /// selection to the clipboard or running a session-management command.
    pub fn handle_event(&mut self, event: AppEvent) -> AppResult<Option<SendAction>> {
        super::reducer::reduce_event(self, event)
    }

    /// Show a prompt a run is blocked on. An open question being answered
    /// is parked with its draft, not discarded.
    pub fn show_blocking_prompt(&mut self, prompt: AppMode) {
        super::reducer::ask_user::show_blocking_prompt(
            &mut self.mode,
            &mut self.parked_question,
            prompt,
        );
    }

    /// The handler boundary: the outcome of a key, event or action handler.
    /// A failure of an ordinary interaction (a refused daemon request, a
    /// failed session operation) becomes a chat error and the TUI keeps
    /// running; `None` tells the caller the interaction produced nothing.
    /// Only failures that leave nothing to run (a terminal that cannot draw,
    /// no daemon at startup) are propagated by their callers instead.
    pub fn settle<T, E: std::fmt::Display>(&mut self, outcome: Result<T, E>) -> Option<T> {
        match outcome {
            Ok(value) => Some(value),
            Err(error) => {
                tracing::warn!(%error, "interaction failed");
                self.chat.end_text();
                self.chat.push_error(&format!("{error:#}"));
                self.scroll = usize::MAX;
                None
            }
        }
    }

    /// Open the dialog for the permission request the session waits on, once
    /// per request: the runtime snapshot keeps listing a request until the
    /// daemon's next report, so an answered one must not reopen.
    pub fn open_waiting_permission(&mut self) {
        if !matches!(self.mode, AppMode::Chat) {
            return;
        }
        let Some(request) = &self.session_runtime.waiting_permission else {
            return;
        };
        if !self.shown_permission_requests.insert(request.id.clone()) {
            return;
        }
        self.mode = AppMode::PermissionConfirm(crate::state::PermissionConfirmState {
            request_id: request.id.clone(),
            request: request.request.clone(),
            show_script: false,
        });
    }

    /// Whether the open dialog holds a request a run waits on (a permission
    /// or workspace approval, or a blocking question). Such a request is
    /// shown once, so the dialog must stay until it is answered.
    fn holds_pending_request(&self) -> bool {
        match &self.mode {
            AppMode::PermissionConfirm(_) | AppMode::WorkspaceConfirm(_) => true,
            AppMode::AskUser(state) => {
                state.blocking
                    || state.request.is_some()
                    || self
                        .session_runtime
                        .waiting_ask_user
                        .as_ref()
                        .is_some_and(|waiting| waiting.id == state.request_id)
            }
            _ => false,
        }
    }

    /// Close a blocking dialog once its request is no longer the one the
    /// session waits on: another client answered it, or it was withdrawn.
    pub fn close_resolved_prompts(&mut self) {
        match &self.mode {
            AppMode::PermissionConfirm(state)
                if self
                    .session_runtime
                    .waiting_permission
                    .as_ref()
                    .is_none_or(|request| request.id != state.request_id) =>
            {
                self.mode = AppMode::Chat;
            }
            AppMode::WorkspaceConfirm(state)
                if state.request.is_none()
                    && self
                        .session_runtime
                        .waiting_workspace
                        .as_ref()
                        .is_none_or(|request| request.id != state.request_id) =>
            {
                self.mode = AppMode::Chat;
            }
            AppMode::AskUser(state)
                if state.blocking
                    && state.request.is_none()
                    && self
                        .session_runtime
                        .waiting_ask_user
                        .as_ref()
                        .is_none_or(|request| request.id != state.request_id) =>
            {
                self.mode = AppMode::Chat;
            }
            _ => {}
        }
    }

    /// Close the permission dialog once its request is no longer the one the
    /// session waits on: another client answered it, or it was withdrawn.
    pub fn close_resolved_permission(&mut self) {
        self.close_resolved_prompts();
    }

    /// Reconcile the open-question docked panel with `session_runtime.open_questions`.
    ///
    /// Returns `true` when a fresh open question arrived (`0 -> N`) so the caller
    /// can ring the terminal bell.
    pub fn reconcile_open_questions(&mut self) -> bool {
        let open = self.session_runtime.open_questions.clone();
        let had_none = self.open_question_count == 0;
        self.open_question_count = open.len();
        if had_none && let Some(first) = open.into_iter().next() {
            self.offer_open_question(AskUserState::for_open_question(first));
            true
        } else {
            if self.open_question_count == 0
                && matches!(
                    self.mode,
                    AppMode::AskUser(ref state) if !state.blocking
                )
            {
                // Every open question went away (answered or withdrawn elsewhere):
                // the docked panel closes on its own; a blocking prompt is not
                // touched.
                self.mode = AppMode::Chat;
            }
            false
        }
    }

    /// `/permission` re-asks the launch directory's access decision — the
    /// repo-trust sheet inside a worktree, the write-grant outside one.
    /// The repo-trust sheet opens on the persisted level, so it shows what
    /// is in force; the answer overwrites it.
    fn open_permission_gate(&self) {
        let home = may_protocol::session_layout::MayHomePaths::new(
            self.session_manager.may_dir().to_path_buf(),
        );
        let config_path = self.session_manager.current_profile_id().map_or_else(
            || home.workspace_config(),
            |id| home.profile_home(id).workspace_config(),
        );
        let cwd = self.cwd.clone();
        let tx = self.event_tx.clone();
        unblock(move || {
            let result = if let Some(worktree) = may_client::repo_search::worktree_root(&cwd) {
                match may_client::trust::persisted_level(&worktree, &config_path) {
                    Ok(current) => {
                        let kind = may_config::repo_kind::repo_kind(&worktree);
                        Ok(super::event::PermissionGateData::RepoTrust {
                            worktree,
                            kind,
                            current,
                            config_path,
                        })
                    }
                    Err(error) => Err(format!(
                        "Cannot read repository trust from {}: {error}",
                        config_path.display()
                    )),
                }
            } else {
                match may_client::workspace::WorkspaceConfig::load(&config_path) {
                    Ok(config) => Ok(super::event::PermissionGateData::LaunchGrant {
                        has_write_access: config.has_write_access(&cwd),
                        path: cwd,
                        config_path,
                    }),
                    Err(error) => Err(format!(
                        "Cannot read workspace config from {}: {error}",
                        config_path.display()
                    )),
                }
            };
            let _ = tx.try_send(AppEvent::PermissionGateLoaded(result));
        })
        .detach();
    }

    /// Apply the `/permission` sheet data resolved off the UI thread.
    pub(super) fn apply_permission_gate(
        &mut self,
        result: Result<super::event::PermissionGateData, String>,
    ) {
        match result {
            Ok(super::event::PermissionGateData::RepoTrust {
                worktree,
                kind,
                current,
                config_path,
            }) => {
                let mut ask = AskUserState::for_open_question(may_client::trust::question_for(
                    &kind, &worktree,
                ));
                if let Some(cursor) = current.and_then(|level| {
                    ask.questions[0]
                        .option
                        .iter()
                        .position(|option| may_client::trust::option_level(option) == Some(level))
                }) {
                    ask.question_states[0].cursor = cursor;
                }
                self.mode = AppMode::RepoTrust(crate::state::RepoTrustState {
                    ask,
                    worktree,
                    kind,
                    config_path,
                });
            }
            Ok(super::event::PermissionGateData::LaunchGrant {
                path,
                config_path,
                has_write_access,
            }) => {
                // Writable directories open on the grant option, read-only ones
                // on "keep it read-only".
                self.mode = AppMode::LaunchGrant(crate::state::LaunchGrantState {
                    path,
                    config_path,
                    selected: usize::from(!has_write_access),
                });
            }
            Err(error) => {
                self.chat.push_error(&error);
            }
        }
    }

    /// Offer the open-question panel: it opens now when the chat is up,
    /// parks behind whatever screen is open otherwise. Used when a new open
    /// question arrives so the user sees it without the panel ripping a
    /// different screen away.
    pub fn offer_open_question(&mut self, state: AskUserState) {
        if matches!(self.mode, AppMode::Chat) {
            self.mode = AppMode::AskUser(state);
        } else {
            self.parked_question = Some(state);
        }
    }

    /// Bring back the parked open question once the screen is free.
    pub fn restore_parked_question(&mut self) {
        super::reducer::ask_user::restore_parked_question(
            &mut self.mode,
            &mut self.parked_question,
        );
    }

    /// Show a status notice that clears itself after [`STATUS_NOTICE_TTL`]
    /// — or the moment the user presses a key. Notices are transient by
    /// construction; nothing lingers on screen.
    pub fn set_status(&mut self, text: impl Into<String>) {
        self.status = Some(StatusNotice::transient(text, STATUS_NOTICE_TTL));
    }

    /// Show a status notice that stays until [`Self::clear_persistent_status`]
    /// or another status replaces it — for live state like a quota-reset wait.
    pub fn set_persistent_status(&mut self, text: impl Into<String>) {
        self.status = Some(StatusNotice::persistent(text));
    }

    /// Drop a persistent notice; transient notices are untouched.
    pub fn clear_persistent_status(&mut self) {
        if self
            .status
            .as_ref()
            .is_some_and(StatusNotice::is_persistent)
        {
            self.status = None;
        }
    }

    /// Whether an agent run is still in flight for the current session —
    /// a turn this client follows or one the daemon reports.
    #[must_use]
    pub const fn agent_busy(&self) -> bool {
        self.processing || !self.session_runtime.state.is_idle()
    }

    /// Whether the current session's agent has background work alive: a
    /// terminal job still running or a subagent run in flight.
    #[must_use]
    pub fn agent_has_background_work(&self) -> bool {
        !self.subagents.is_empty()
            || self
                .jobs
                .iter()
                .any(|job| job.status == aither_sandbox::JobStatus::Running)
    }

    /// Whether the current session's agent is working: a run in flight or
    /// background work alive.
    #[must_use]
    pub fn agent_working(&self) -> bool {
        self.agent_busy() || self.agent_has_background_work()
    }

    /// Answer a quit request: quits at once when the agent is not working,
    /// and asks first what happens to a working agent — a run in flight or
    /// background work alive. A quit request repeated while the dialog is up
    /// leaves the agent running.
    fn request_quit(&mut self) -> Option<SendAction> {
        if matches!(self.mode, AppMode::QuitConfirm(_)) || !self.agent_working() {
            return Some(SendAction::Quit);
        }
        self.quit_pending = false;
        self.status = None;
        let return_to = std::mem::replace(&mut self.mode, AppMode::Chat);
        self.mode = AppMode::QuitConfirm(QuitConfirmState {
            return_to: Box::new(return_to),
        });
        None
    }

    /// Text for the status line; `None` once a transient notice's deadline
    /// passed, even before the next tick sweeps it.
    #[must_use]
    pub fn status_text(&self) -> Option<&str> {
        self.status
            .as_ref()
            .filter(|notice| !notice.expired(std::time::Instant::now()))
            .map(|notice| notice.text.as_str())
    }

    /// Get the currently active text input field, if any.
    fn active_text_input(&mut self) -> Option<ActiveTextInput<'_>> {
        // Check mode-specific inputs first
        match &self.mode {
            AppMode::Chat => {
                // Chat has special handling for large pastes (attachments)
                return Some(ActiveTextInput::Composer {
                    input: &mut self.input,
                    cursor: &mut self.cursor,
                });
            }
            AppMode::Config => {
                // Handle all config edit modes via a single match
                match &mut self.config_state.edit_mode {
                    ConfigEditMode::CustomProvider {
                        focused_field,
                        name,
                        base_url,
                        api_key,
                        cursor,
                        ..
                    } => {
                        let input = match *focused_field {
                            0 => name,
                            1 => base_url,
                            _ => api_key,
                        };
                        return Some(ActiveTextInput::Cursored { input, cursor });
                    }
                    ConfigEditMode::Text { input, cursor } => {
                        return Some(ActiveTextInput::Cursored { input, cursor });
                    }
                    _ => {}
                }
            }
            AppMode::OpenrouterAuth => {
                if let Some(OpenrouterAuthStatus::ManualEntry { input, .. }) =
                    &mut self.openrouter_auth_status
                {
                    return Some(ActiveTextInput::Simple {
                        input,
                        filter: PasteFilter::Any,
                    });
                }
            }
            AppMode::SessionSelect => {
                return Some(ActiveTextInput::Simple {
                    input: &mut self.session_search,
                    filter: PasteFilter::Any,
                });
            }
            AppMode::ResumePicker(_) => {
                if let AppMode::ResumePicker(state) = &mut self.mode {
                    return Some(ActiveTextInput::Simple {
                        input: &mut state.search,
                        filter: PasteFilter::Any,
                    });
                }
            }
            AppMode::TierModelPicker => {
                return Some(ActiveTextInput::Simple {
                    input: &mut self.tier_picker_query,
                    filter: PasteFilter::Any,
                });
            }
            AppMode::McpManage => match self.mcp_add_mode {
                McpAddMode::Name => {
                    return Some(ActiveTextInput::Simple {
                        input: &mut self.mcp_add_name,
                        filter: PasteFilter::Identifier,
                    });
                }
                McpAddMode::Command => {
                    return Some(ActiveTextInput::Simple {
                        input: &mut self.mcp_add_command,
                        filter: PasteFilter::Any,
                    });
                }
                McpAddMode::None => {}
            },
            AppMode::SshManage => match self.ssh_add_mode {
                SshAddMode::Name => {
                    return Some(ActiveTextInput::Simple {
                        input: &mut self.ssh_add_name,
                        filter: PasteFilter::Identifier,
                    });
                }
                SshAddMode::Target => {
                    return Some(ActiveTextInput::Simple {
                        input: &mut self.ssh_add_target,
                        filter: PasteFilter::Any,
                    });
                }
                SshAddMode::None => {}
            },
            AppMode::CloudManage => {
                if let Some(login) = self.cloud_login.as_mut() {
                    return Some(ActiveTextInput::Simple {
                        input: login,
                        filter: PasteFilter::Identifier,
                    });
                }
            }
            AppMode::SkillManage => {
                match self.skill_add_mode {
                    SkillAddMode::ForgeRepo => {
                        return Some(ActiveTextInput::Simple {
                            input: &mut self.skill_repo_input,
                            filter: PasteFilter::ForgeRepo,
                        });
                    }
                    SkillAddMode::None => {
                        // Skill search is always active in SkillManage
                        return Some(ActiveTextInput::Simple {
                            input: &mut self.skill_search,
                            filter: PasteFilter::Any,
                        });
                    }
                }
            }
            AppMode::AskUser(_) => {
                if let AppMode::AskUser(state) = &mut self.mode {
                    let secret = state.current_secret().is_some();
                    if let Some(qs) = state.current_state_mut()
                        && (qs.custom_mode || secret)
                    {
                        if secret {
                            qs.declined = false;
                        }
                        return Some(ActiveTextInput::Simple {
                            input: &mut qs.custom_text,
                            filter: PasteFilter::Any,
                        });
                    }
                }
            }
            // FilePicker is handled separately (has its own insert_str method)
            _ => {}
        }
        None
    }

    /// Terminal paste (bracketed paste). When the payload resolves to a
    /// filesystem path — how terminals that materialize pasted images as
    /// files deliver them (iTerm2, cmux-style temp-file bridges, dragged
    /// files, Finder copies) — the path is read on a worker and an image
    /// attaches; anything else pastes as text unchanged.
    pub(super) fn handle_paste_event(&mut self, text: String) -> Option<SendAction> {
        if matches!(self.mode, AppMode::Chat)
            && self.clipboard_rx.is_none()
            && pasted_image_path_candidate(&text).is_some()
        {
            self.spawn_image_path_attach(text);
            return None;
        }
        self.handle_bracketed_paste(text)
    }

    /// Read a pasted file reference on a worker thread: an image attaches,
    /// anything else pastes as the original text through the channel.
    fn spawn_image_path_attach(&mut self, pasted: String) {
        let Some(path) = pasted_image_path_candidate(&pasted) else {
            return;
        };
        let (tx, rx) = async_channel::bounded(1);
        self.clipboard_rx = Some(rx);
        self.pending_attachment_jobs = self.pending_attachment_jobs.saturating_add(1);
        spawn(async move {
            let result = match unblock(move || read_pasted_image_file(&path)).await {
                Ok(Some(image)) => Ok(ClipboardPasteResult::image(image)),
                Ok(None) => Ok(ClipboardPasteResult::text(pasted)),
                Err(e) => Err(TuiError::from(e)),
            };
            let _ = tx.send(result).await;
        })
        .detach();
    }

    /// Index of the last attached pasted-text item matching `text`.
    fn find_matching_pasted_attachment(&self, text: &str) -> Option<usize> {
        self.attachments.iter().rposition(
            |att| matches!(att, Attachment::PastedText { content, .. } if content == text),
        )
    }

    /// Remove the pasted-text attachment at `index` and return its on-disk
    /// file path, if one was saved.
    fn remove_pasted_attachment(&mut self, index: usize) -> Option<PathBuf> {
        match self.attachments.remove(index) {
            Attachment::PastedText { saved_path, .. } => saved_path,
            other => {
                self.attachments.insert(index, other);
                None
            }
        }
    }

    /// Insert `text` inline into the chat composer at the current cursor.
    fn insert_chat_inline_paste(&mut self, text: &str) {
        self.history.reset_navigation();
        self.cursor = grapheme::insert_str(&mut self.input, self.cursor, text);
        self.update_completion_state();
    }

    /// Route pasted text — a terminal paste event or a Ctrl+V clipboard
    /// read — into the focused input, or an attachment when it exceeds the
    /// inline limit.
    pub(super) fn handle_bracketed_paste(&mut self, text: String) -> Option<SendAction> {
        let text = pasted_text::normalize_line_endings(text);

        // Chat mode: pastes up to INLINE_PASTE_CHAR_LIMIT insert inline
        // (multiline included). Longer pastes attach first; pasting the exact
        // same text again inlines it up to REPASTE_INLINE_CHAR_LIMIT.
        if matches!(self.mode, AppMode::Chat) && !pasted_text::fits_inline(&text) {
            if let Some(index) = self.find_matching_pasted_attachment(&text) {
                if pasted_text::can_repaste_inline(&text) {
                    if let Some(path) = self.remove_pasted_attachment(index) {
                        unblock(move || {
                            #[allow(
                                clippy::disallowed_methods,
                                reason = "isolated inside blocking::unblock"
                            )]
                            let result = std::fs::remove_file(&path);
                            if let Err(error) = result
                                && error.kind() != std::io::ErrorKind::NotFound
                            {
                                tracing::debug!(
                                    path = %path.display(),
                                    %error,
                                    "failed to remove inlined paste file"
                                );
                            }
                        })
                        .detach();
                    }
                    self.insert_chat_inline_paste(&text);
                    self.set_status("Pasted inline");
                    return None;
                }
                self.set_status(STATUS_TEXT_ALREADY_ATTACHED);
                return None;
            }
            if pasted_text::is_large(&text) {
                self.set_status("Saving pasted text...");
                self.enqueue_paste_result(Ok(ClipboardPasteResult::text(text)));
                return None;
            }
            self.attachments.push(Attachment::PastedText {
                content: text,
                saved_path: None,
            });
            self.set_status(STATUS_TEXT_ATTACHED_REPASTE);
            return None;
        }

        // Use first line only for non-chat inputs (URLs, API keys, etc. are single-line)
        let text = if matches!(self.mode, AppMode::Chat) {
            text
        } else {
            text.lines().next().unwrap_or("").to_string()
        };

        if text.is_empty() {
            return None;
        }

        // Handle FilePicker separately (has its own insert_str method)
        if matches!(self.mode, AppMode::FilePicker) {
            if let Some(picker) = &mut self.file_picker {
                picker.insert_str(&text);
            }
            return None;
        }

        // Get active text input and paste into it
        match self.active_text_input() {
            Some(ActiveTextInput::Composer { input, cursor }) => {
                *cursor = grapheme::insert_str(input, *cursor, &text);
                self.history.reset_navigation();
                self.update_completion_state();
            }
            Some(ActiveTextInput::Cursored { input, cursor }) => {
                *cursor = grapheme::insert_str(input, *cursor, &text);
            }
            Some(ActiveTextInput::Simple { input, filter }) => {
                let filtered = filter.filter(&text);
                input.push_str(&filtered);
            }
            None => {}
        }

        None
    }

    /// Handle a key event.
    ///
    /// `AppResult` is this handler family's contract — callers and tests
    /// match on it, and failing paths reappear whenever a key gains one.
    #[allow(clippy::unnecessary_wraps)]
    pub(super) fn handle_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> AppResult<Option<SendAction>> {
        // Any key ends the fireworks and is spent on that.
        if self.new_year.animating() {
            self.new_year.stop();
            return Ok(None);
        }
        // Alt+Up/Down scroll the sidebar, Alt+E opens every section and detail,
        // Alt+Enter submits a queued message to run after the current turn.
        if modifiers.contains(KeyModifiers::ALT) && matches!(self.mode, AppMode::Chat) {
            match code {
                KeyCode::Up => {
                    self.sidebar.scroll_up(SIDEBAR_KEY_STEP_LINES);
                    return Ok(None);
                }
                KeyCode::Down => {
                    self.sidebar.scroll_down(SIDEBAR_KEY_STEP_LINES);
                    return Ok(None);
                }
                KeyCode::Char('e') => {
                    self.sidebar.toggle_expand_all();
                    return Ok(None);
                }
                KeyCode::Enter => {
                    if self.quit_pending {
                        self.quit_pending = false;
                        self.status = None;
                    }
                    return Ok(self.submit_chat_input(PendingUserMessageMode::Queue));
                }
                _ => {}
            }
        }
        // Global shortcuts
        if modifiers.contains(KeyModifiers::CONTROL) {
            match code {
                KeyCode::Char('c') => {
                    if self.copy_selection_to_clipboard() {
                        self.quit_pending = false;
                        return Ok(None);
                    }

                    // Double-press Ctrl+C to quit
                    if self.quit_pending {
                        return Ok(self.request_quit());
                    }
                    // First Ctrl+C: clear input and show exit hint
                    self.quit_pending = true;
                    self.input.clear();
                    self.cursor = 0;
                    self.attachments.clear();
                    self.completion.cancel();
                    self.set_status("^C Press Ctrl+C again to exit");
                    return Ok(None);
                }
                KeyCode::Char('q') => return Ok(self.request_quit()),
                // Ctrl+V pastes the system clipboard through the same path
                // as a terminal paste; bound globally so every text input
                // can use it.
                KeyCode::Char('v' | 'V') => {
                    self.handle_paste();
                    return Ok(None);
                }
                // Ctrl+Left (open questions), Ctrl+N (new session) and Ctrl+P
                // (profiles / sessions) replace the screen or the session; a
                // dialog a run waits on is answered first, so they do nothing
                // while one is open.
                KeyCode::Left | KeyCode::Char('n' | 'p') if self.holds_pending_request() => {
                    return Ok(None);
                }
                KeyCode::Left => return Ok(Some(SendAction::OpenQuestions)),
                // Ctrl+F plays the New Year fireworks while the greeting shows.
                KeyCode::Char('f')
                    if matches!(self.mode, AppMode::Chat) && self.new_year.greeting() =>
                {
                    self.new_year.start();
                    return Ok(None);
                }
                // Ctrl+B shows/hides the right sidebar (wide terminals only).
                KeyCode::Char('b') => {
                    self.sidebar.enabled = !self.sidebar.enabled;
                    return Ok(None);
                }
                KeyCode::Char('n') => {
                    self.quit_pending = false;
                    self.status = None;
                    return Ok(Some(SendAction::NewSession));
                }
                KeyCode::Char('p') => {
                    self.quit_pending = false;
                    self.status = None;
                    if self.profiles.len() > 1 {
                        // Open profile select popup
                        self.profile_selected = self
                            .profiles
                            .iter()
                            .position(|p| Some(p.id.as_str()) == self.current_profile_id.as_deref())
                            .unwrap_or(0);
                        self.mode = AppMode::ProfileSelect;
                    } else {
                        // Only one profile, open session list directly
                        self.session_view = super::state::SessionView::Recent;
                        self.load_session_list();
                    }
                    return Ok(None);
                }
                _ => {}
            }
        }

        // Cmd+V (super+V): terminals forwarding super-modified keys via the
        // kitty keyboard protocol deliver it here; the same paste path as
        // Ctrl+V.
        if modifiers.contains(KeyModifiers::SUPER) && matches!(code, KeyCode::Char('v' | 'V')) {
            self.handle_paste();
            return Ok(None);
        }

        // Cmd+Enter (Ctrl where Cmd cannot reach the app) opens the link
        // under the pointer, as the same-modified click does.
        if matches!(self.mode, AppMode::Chat)
            && super::ui::links::dispatch_enter(
                self.link_opener.as_ref(),
                code,
                modifiers,
                self.hovered_link().as_ref(),
            )
        {
            return Ok(None);
        }

        // Reset quit confirmation on any other input
        if self.quit_pending {
            self.quit_pending = false;
            self.status = None;
        }

        // The per-mode handlers see the key code alone, so a modified
        // character with no binding above must not reach them as text.
        if matches!(code, KeyCode::Char(_))
            && modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return Ok(None);
        }

        match &self.mode {
            AppMode::Chat => Ok(self.handle_chat_key(code)),
            AppMode::SessionSelect => Ok(super::reducer::navigation::handle_session_select_key(
                self, code,
            )),
            AppMode::FilePicker => Ok(super::reducer::navigation::handle_file_picker_key(
                self, code,
            )),
            AppMode::Help => Ok(super::reducer::navigation::handle_help_key(self, code)),
            AppMode::ToolDetail => Ok(super::reducer::navigation::handle_tool_detail_key(
                self, code,
            )),
            AppMode::Config => Ok(self.handle_config_key(code, modifiers)),
            AppMode::ModelSelect => Ok(self.handle_model_select_key(code)),
            AppMode::EffortSelect => Ok(self.handle_effort_select_key(code)),
            AppMode::TierModelPicker => Ok(self.handle_tier_model_picker_key(code)),
            AppMode::CopilotAuth => Ok(super::reducer::manage::handle_copilot_auth_key(self, code)),
            AppMode::ChatgptAuth => Ok(super::reducer::manage::handle_chatgpt_auth_key(self, code)),
            AppMode::Login => Ok(super::reducer::manage::handle_login_key(self, code)),
            AppMode::ForgeAuth => Ok(super::reducer::manage::handle_forge_auth_key(self, code)),
            AppMode::Connect(_) => {
                super::connect::handle_connect_key(self, code);
                Ok(None)
            }
            AppMode::GrokAuth => Ok(super::reducer::manage::handle_grok_auth_key(self, code)),
            AppMode::QuotioAuth => Ok(super::reducer::manage::handle_quotio_auth_key(self, code)),
            AppMode::OpenrouterAuth => Ok(super::reducer::manage::handle_openrouter_auth_key(
                self, code,
            )),
            AppMode::PermissionConfirm(_) => Ok(
                super::reducer::manage::handle_permission_confirm_key(self, code),
            ),
            AppMode::WorkspaceConfirm(_) => Ok(
                super::reducer::manage::handle_workspace_confirm_key(self, code),
            ),
            AppMode::LaunchGrant(_) => {
                Ok(super::reducer::manage::handle_launch_grant_key(self, code))
            }
            AppMode::RepoTrust(_) => {
                Ok(super::reducer::ask_user::handle_repo_trust_key(self, code))
            }
            AppMode::McpManage => Ok(super::reducer::manage::handle_mcp_key(self, code)),
            AppMode::SshManage => Ok(super::reducer::manage::handle_ssh_key(self, code)),
            AppMode::CloudManage => Ok(super::reducer::manage::handle_cloud_key(self, code)),
            AppMode::AskUser(_) => Ok(super::reducer::ask_user::handle_ask_user_key(self, code)),
            AppMode::SkillManage => Ok(super::reducer::manage::handle_skill_key(self, code)),
            AppMode::ProfileSelect => Ok(super::reducer::navigation::handle_profile_select_key(
                self, code,
            )),
            AppMode::Rewind(_) => Ok(super::reducer::navigation::handle_rewind_key(self, code)),
            AppMode::ResumePicker(_) => Ok(super::reducer::navigation::handle_resume_picker_key(
                self, code,
            )),
            AppMode::Jobs => Ok(super::reducer::navigation::handle_jobs_key(self, code)),
            AppMode::JobDetail(_) => Ok(super::reducer::navigation::handle_job_detail_key(
                self, code,
            )),
            AppMode::Bots(_) => Ok(super::reducer::navigation::handle_bots_key(self, code)),
            AppMode::Btw(_) => Ok(super::reducer::navigation::handle_btw_key(self, code)),
            AppMode::Progress(_) => Ok(super::reducer::navigation::handle_progress_key(self, code)),
            AppMode::ImageView(_) => Ok(super::reducer::navigation::handle_image_view_key(
                self, code,
            )),
            AppMode::QuitConfirm(_) => {
                Ok(super::reducer::manage::handle_quit_confirm_key(self, code))
            }
        }
    }

    /// Get filtered skill list based on search query.
    pub fn filtered_skills(&self) -> Vec<&may_client::skill::SkillInfo> {
        if self.skill_search.is_empty() {
            self.skill_list.iter().collect()
        } else {
            let query = self.skill_search.to_lowercase();
            self.skill_list
                .iter()
                .filter(|s| {
                    s.name.to_lowercase().contains(&query)
                        || s.description.to_lowercase().contains(&query)
                })
                .collect()
        }
    }

    /// Get filtered sessions based on search query.
    /// Searches in both title and content preview.
    pub fn filtered_sessions(&self) -> Vec<(usize, &SessionSummary)> {
        if self.session_search.is_empty() {
            self.session_list.iter().enumerate().collect()
        } else {
            let query = self.session_search.to_lowercase();
            self.session_list
                .iter()
                .enumerate()
                .filter(|(_, s)| {
                    // Search in title
                    s.title
                        .as_ref()
                        .is_some_and(|t| t.to_lowercase().contains(&query))
                        // Search in content preview
                        || s.content_preview.to_lowercase().contains(&query)
                })
                .collect()
        }
    }

    /// Open the Claude Code resume picker and list transcripts off the event loop.
    fn open_resume_picker(&mut self) {
        self.completion.cancel();
        self.mode = AppMode::ResumePicker(ResumePickerState::loading());
        let tx = self.event_tx.clone();
        spawn(async move {
            let sessions = unblock(may_client::session::import::list_claude_sessions).await;
            let _ = tx.send(AppEvent::ResumeSessionsLoaded(sessions)).await;
        })
        .detach();
    }

    /// Trigger async loading of session list for the session select popup.
    /// Uses profile sessions when a profile is active, falls back to flat list.
    pub fn load_session_list(&mut self) {
        let tx = self.event_tx.clone();
        let Some(client) = self.btw_daemon.clone() else {
            return;
        };
        let profile_id = self.current_profile_id.clone();

        spawn(async move {
            if let Some(pid) = profile_id {
                let result = client
                    .get::<may_protocol::profile::ProfileSessions>(&format!(
                        "/api/profiles/{pid}/sessions"
                    ))
                    .await;
                let _ = tx
                    .send(AppEvent::ProfileSessionsLoaded(
                        result.map_err(TuiError::from),
                    ))
                    .await;
            } else {
                let result = client
                    .get::<Vec<may_client::client::WireSession>>("/api/sessions")
                    .await
                    .map(|sessions| {
                        sessions
                            .into_iter()
                            .map(|session| may_protocol::session_summary::SessionSummary {
                                id: may_protocol::session_summary::SessionId::from_string(
                                    session.id,
                                ),
                                title: Some(session.title),
                                model: Some(session.model),
                                profile_id: session.profile_id,
                                pinned: false,
                                archived: false,
                                folder_id: None,
                                pin_sort_order: None,
                                message_count: 0,
                                created_at: None,
                                updated_at: None,
                                content_preview: String::new(),
                                reasoning_effort: session.reasoning_effort,
                                repo: session.repo,
                                runtime:
                                    may_protocol::session_runtime::SessionRuntimeSummary::default(),
                                working: false,
                            })
                            .collect()
                    });
                let _ = tx
                    .send(AppEvent::SessionsLoaded(result.map_err(TuiError::from)))
                    .await;
            }
        })
        .detach();
        self.set_status("Loading sessions...");
    }

    /// Build a flat session list from profile sessions for navigation.
    /// The recent view lists pinned items first, then regular sessions; the
    /// archive view lists the archived ones.
    pub fn build_session_list_from_profile(&mut self) {
        let Some(ref ps) = self.profile_sessions else {
            self.session_list.clear();
            return;
        };

        if self.session_view == super::state::SessionView::Archive {
            self.session_list.clone_from(&ps.archived);
            return;
        }

        let mut list = Vec::new();

        // Pinned items
        for item in &ps.pinned {
            match item {
                PinnedItem::Session(s) => list.push((**s).clone()),
                PinnedItem::Folder { sessions, .. } => {
                    list.extend(sessions.iter().cloned());
                }
            }
        }

        // Regular sessions, grouped by project
        list.extend(may_client::session::group_sessions(
            ps.regular.clone(),
            |session| session.repo.as_deref(),
        ));

        self.session_list = list;
    }

    /// The provider type serving `selector`, when that provider is configured.
    fn provider_type_for_selector(
        &self,
        selector: &may_protocol::model_selector::ModelSelector,
    ) -> Option<may_config::config::ProviderType> {
        self.config
            .provider
            .get(selector.provider_id())
            .map(|instance| instance.resolve_type(selector.provider_id()))
    }

    /// The provider type serving the session's current model; picks the
    /// effort ladder's vocabulary.
    fn current_provider_type(&self) -> Option<may_config::config::ProviderType> {
        let model = self
            .current_model
            .clone()
            .or_else(|| self.config.last_model.as_ref().map(ToString::to_string))?;
        let selector = model
            .parse::<may_protocol::model_selector::ModelSelector>()
            .ok()?;
        self.provider_type_for_selector(&selector)
    }

    /// Fetch the session's stored reasoning effort so the popup highlights
    /// the level other clients may have set.
    fn fetch_current_effort(&self) {
        let (Some(client), Some(session_id)) = (
            self.btw_daemon.clone(),
            self.session_manager
                .current()
                .filter(|session| session.persisted)
                .map(|s| s.id.clone()),
        ) else {
            return;
        };
        let tx = self.event_tx.clone();
        spawn(async move {
            if let Ok(session) = client
                .get::<may_client::client::WireSession>(&format!(
                    "/api/sessions/{}",
                    session_id.as_str()
                ))
                .await
            {
                let _ = tx
                    .send(AppEvent::EffortLoaded(session.reasoning_effort))
                    .await;
            }
        })
        .detach();
    }

    /// Get the current profile name for display.
    pub fn current_profile_name(&self) -> Option<&str> {
        let pid = self.current_profile_id.as_deref()?;
        self.profiles
            .iter()
            .find(|p| p.id == pid)
            .map(|p| p.name.as_str())
    }

    /// Follows the daemon's pushed session lists of the current profile
    /// while `SessionSelect` is open, and stops once it closes.
    pub fn sync_profile_follow(&mut self) {
        let wanted = match (&self.mode, &self.current_profile_id, &self.btw_daemon) {
            (AppMode::SessionSelect, Some(profile_id), Some(_)) => Some(profile_id.clone()),
            _ => None,
        };
        if self.profile_follow.as_ref().map(|(id, _)| id) == wanted.as_ref() {
            return;
        }
        if let Some((_, task)) = self.profile_follow.take() {
            task.abort();
        }
        if let (Some(profile_id), Some(client)) = (wanted, self.btw_daemon.clone()) {
            let task = tokio::spawn(super::remote::follow_profile_sessions(
                client,
                profile_id.clone(),
                self.event_tx.clone(),
            ));
            self.profile_follow = Some((profile_id, task));
        }
    }

    /// Reload profile sessions asynchronously (used after pin/archive mutations).
    pub fn refresh_profile_sessions(&mut self) {
        let Some(pid) = self.current_profile_id.clone() else {
            return;
        };
        let tx = self.event_tx.clone();
        let Some(client) = self.btw_daemon.clone() else {
            return;
        };

        spawn(async move {
            let result = client
                .get::<may_protocol::profile::ProfileSessions>(&format!(
                    "/api/profiles/{pid}/sessions"
                ))
                .await;
            let _ = tx
                .send(AppEvent::ProfileSessionsLoaded(
                    result.map_err(TuiError::from),
                ))
                .await;
        })
        .detach();
    }

    /// Start the Copilot OAuth device flow.
    ///
    /// This sets the mode to `CopilotAuth` and status to `RequestingCode`.
    /// The caller should then spawn an async task to perform the OAuth flow.
    pub fn start_copilot_auth(&mut self) {
        self.mode = AppMode::CopilotAuth;
        self.copilot_auth_status = Some(CopilotAuthStatus::RequestingCode);
    }

    /// Update the Copilot auth status with the device code info.
    pub fn set_copilot_device_code(&mut self, user_code: String, verification_uri: String) {
        self.copilot_auth_status = Some(CopilotAuthStatus::WaitingForUser {
            user_code,
            verification_uri,
        });
    }

    /// Mark Copilot auth as successful and return to config.
    pub fn copilot_auth_success(&mut self) {
        self.copilot_auth_status = Some(CopilotAuthStatus::Success);
    }

    /// Mark Copilot auth as failed.
    pub fn copilot_auth_failed(&mut self, error: String) {
        self.copilot_auth_status = Some(CopilotAuthStatus::Failed(error));
    }

    /// Start the `ChatGPT` OAuth flow (initial "working" state).
    pub fn start_chatgpt_auth(&mut self) {
        self.mode = AppMode::ChatgptAuth;
        self.chatgpt_auth_status = Some(ChatgptAuthStatus::Working);
    }

    /// Show the browser loopback authorization URL.
    pub fn set_chatgpt_auth_url(&mut self, url: String) {
        self.chatgpt_auth_status = Some(ChatgptAuthStatus::WaitingForCallback { url });
    }

    /// Switch the `ChatGPT` auth screen to the device-flow variant.
    pub fn set_chatgpt_device_code(&mut self, user_code: String, verification_uri: String) {
        self.chatgpt_auth_status = Some(ChatgptAuthStatus::WaitingForUser {
            user_code,
            verification_uri,
        });
    }

    /// Mark `ChatGPT` auth as successful.
    pub fn chatgpt_auth_success(&mut self) {
        self.chatgpt_auth_status = Some(ChatgptAuthStatus::Success);
    }

    /// Mark `ChatGPT` auth as failed.
    pub fn chatgpt_auth_failed(&mut self, error: String) {
        self.chatgpt_auth_status = Some(ChatgptAuthStatus::Failed(error));
    }

    /// The screen an OAuth flow returns to when it closes.
    #[must_use]
    pub const fn auth_return_mode(&self) -> AppMode {
        match self.auth_return {
            AuthReturn::Chat => AppMode::Chat,
            AuthReturn::Config => AppMode::Config,
            AuthReturn::Login => AppMode::Login,
        }
    }

    /// Start the xAI Grok OAuth flow (requesting a device code).
    pub fn start_grok_auth(&mut self) {
        self.mode = AppMode::GrokAuth;
        self.grok_auth_status = Some(GrokAuthStatus::RequestingCode);
    }

    /// Show the device-flow verification URL and user code.
    pub fn set_grok_device_code(&mut self, user_code: String, verification_uri: String) {
        self.grok_auth_status = Some(GrokAuthStatus::WaitingForUser {
            user_code,
            verification_uri,
        });
    }

    /// Mark xAI Grok auth as successful.
    pub fn grok_auth_success(&mut self) {
        self.grok_auth_status = Some(GrokAuthStatus::Success);
    }

    /// Mark xAI Grok auth as failed.
    pub fn grok_auth_failed(&mut self, error: String) {
        self.grok_auth_status = Some(GrokAuthStatus::Failed(error));
    }

    /// Start the `OpenRouter` OAuth flow (initial "working" state).
    pub fn start_openrouter_auth(&mut self) {
        self.mode = AppMode::OpenrouterAuth;
        self.openrouter_auth_status = Some(OpenrouterAuthStatus::Working);
    }

    /// Show the browser authorization URL while the loopback listener waits.
    pub fn set_openrouter_auth_url(&mut self, url: String) {
        self.openrouter_auth_status = Some(OpenrouterAuthStatus::WaitingForCallback { url });
    }

    /// Switch the `OpenRouter` screen to manual code/URL entry.
    pub fn set_openrouter_manual_entry(&mut self, url: String) {
        self.openrouter_auth_status = Some(OpenrouterAuthStatus::ManualEntry {
            url,
            input: String::new(),
        });
    }

    /// Mark `OpenRouter` auth as successful.
    pub fn openrouter_auth_success(&mut self) {
        self.openrouter_auth_status = Some(OpenrouterAuthStatus::Success);
    }

    /// Mark `OpenRouter` auth as failed.
    pub fn openrouter_auth_failed(&mut self, error: String) {
        self.openrouter_auth_status = Some(OpenrouterAuthStatus::Failed(error));
    }

    /// Start the Quotio local connection flow.
    pub fn start_quotio_auth(&mut self) {
        self.mode = AppMode::QuotioAuth;
        self.quotio_auth_status = Some(QuotioAuthStatus::Working {
            step: crate::state::QuotioAuthStep::CheckingApp,
        });
    }

    /// Move the Quotio flow to `step`.
    pub fn quotio_auth_step(&mut self, step: crate::state::QuotioAuthStep) {
        self.quotio_auth_status = Some(QuotioAuthStatus::Working { step });
    }

    /// Mark Quotio connected.
    pub fn quotio_auth_success(
        &mut self,
        version: String,
        app_version: Option<String>,
        model_count: usize,
    ) {
        self.quotio_auth_status = Some(QuotioAuthStatus::Success {
            version,
            app_version,
            model_count,
        });
    }

    /// Mark the Quotio flow failed at `step`.
    pub fn quotio_auth_failed(&mut self, step: crate::state::QuotioAuthStep, error: String) {
        self.quotio_auth_status = Some(QuotioAuthStatus::Failed {
            step,
            message: error,
        });
    }

    /// Whether the `/login` provider `id` already has working credentials.
    #[must_use]
    pub fn login_signed_in(&self, id: &str) -> bool {
        match id {
            "chatgpt" => may_harness::chatgpt::has_credentials(),
            "grok" => may_harness::grok::has_credentials(),
            "openrouter" => self
                .config
                .provider
                .get("openrouter")
                .is_some_and(|instance| instance.api_key.is_some()),
            "quotio" => self
                .config
                .provider
                .get("quotio")
                .is_some_and(|instance| instance.api_key.is_some()),
            _ => false,
        }
    }

    /// Submit the current chat input using `delivery_mode` (`Steer` for plain
    /// `Enter`, `Queue` for `Alt+Enter`).
    fn submit_chat_input(&mut self, delivery_mode: PendingUserMessageMode) -> Option<SendAction> {
        if self.completion.is_active() {
            self.completion.cancel();
        }
        if self.has_pending_attachments() {
            self.set_status("Waiting for attachments to finish...");
            return None;
        }
        // `!` prefix: bash mode — run the command locally and send
        // its masked transcript to the agent.
        if self.input.starts_with('!') {
            return self.submit_bash();
        }
        // `/secret KEY VALUE` stores to the keychain; it must never
        // enter input history or the persisted transcript.
        if self.input.trim() == "/secret" || self.input.trim_start().starts_with("/secret ") {
            return self.submit_secret();
        }
        // Send as message (slash commands only work from menu selection)
        if !self.input.is_empty() || !self.attachments.is_empty() {
            return self.prepare_message(delivery_mode);
        }
        None
    }

    /// Handle key in chat mode (unified input + navigation).
    fn handle_chat_key(&mut self, code: KeyCode) -> Option<SendAction> {
        match code {
            KeyCode::Enter => {
                // Accept a palette item when one is selected. An empty
                // palette (slash command plus arguments) must fall through
                // so `/resume-claude <id>` submits.
                if self.completion.has_matches() {
                    let mode = self.completion.mode;
                    if let Some(item) = self.completion.complete() {
                        let cmd = item.insert.clone();
                        self.completion.cancel();

                        // For slash commands, execute directly without showing in input
                        if mode == CompletionMode::Slash {
                            self.input.clear();
                            self.cursor = 0;
                            let command = SlashCommand::from_name(&cmd)
                                .expect("completion lists only table commands");
                            return self.execute_slash_command(command);
                        }

                        // For file completion, insert into input
                        self.accept_completion(&cmd);
                    }
                    return None;
                }
                return self.submit_chat_input(PendingUserMessageMode::Steer);
            }
            KeyCode::Backspace => {
                self.history.reset_navigation();
                if self.cursor > 0 {
                    // Delete the grapheme before the cursor
                    self.cursor = grapheme::remove_before(&mut self.input, self.cursor);
                    self.update_completion_state();
                } else if !self.attachments.is_empty() {
                    // Cursor at start and has attachments - delete last attachment
                    self.attachments.pop();
                }
            }
            KeyCode::Delete => {
                self.history.reset_navigation();
                if self.cursor < self.input.len() {
                    grapheme::remove_after(&mut self.input, self.cursor);
                    self.update_completion_state();
                }
            }
            KeyCode::Left => {
                self.cursor = grapheme::prev_boundary(&self.input, self.cursor);
            }
            KeyCode::Right => {
                self.cursor = grapheme::next_boundary(&self.input, self.cursor);
            }
            KeyCode::Up => {
                if self.completion.has_matches() {
                    self.completion.prev();
                } else if !self.history.is_navigating()
                    && let Some(next) = grapheme::move_up(&self.input, self.cursor)
                {
                    self.cursor = next;
                } else if let Some(entry) = self.history.prev(&self.input) {
                    self.input = entry.to_string();
                    self.cursor = self.input.len();
                }
            }
            KeyCode::Down => {
                if self.completion.has_matches() {
                    self.completion.next();
                } else if !self.history.is_navigating()
                    && let Some(next) = grapheme::move_down(&self.input, self.cursor)
                {
                    self.cursor = next;
                } else if let Some(entry) = self.history.next_entry() {
                    self.input = entry.to_string();
                    self.cursor = self.input.len();
                } else if self.background.is_some() {
                    // ↓ past the newest history entry opens the background
                    // jobs/subagents panel (status bar hint: `N shells ↓`).
                    self.open_jobs();
                }
            }
            // Mouse capture + alternate screen swallow native terminal
            // scrolling, so chat scrolling must be handled here.
            KeyCode::PageUp => {
                let page = self.chat_scroll_page();
                self.scroll_chat_up(page);
            }
            KeyCode::PageDown => {
                let page = self.chat_scroll_page();
                self.scroll_chat_down(page);
            }
            KeyCode::Home => {
                self.cursor = 0;
            }
            KeyCode::End => {
                self.cursor = self.input.len();
            }
            KeyCode::Esc => {
                if self.prompt_suggestion.is_some() {
                    self.prompt_suggestion = None;
                    self.last_esc_at = Some(std::time::Instant::now());
                } else if self.completion.has_matches() {
                    self.completion.cancel();
                    self.last_esc_at = Some(std::time::Instant::now());
                } else if let Some(steer) = self.queue.pending_steer().cloned() {
                    // Withdraw an unconsumed steer message back into the input
                    // box so the user can edit or cancel it before the next
                    // tool call sends it to the model.
                    self.last_esc_at = None;
                    return Some(SendAction::WithdrawSteer(steer));
                } else if self
                    .last_esc_at
                    .is_some_and(|at| at.elapsed() <= DOUBLE_ESC_WINDOW)
                    && !self.processing
                    && self.open_rewind_picker()
                {
                    // Esc Esc: open the rewind picker.
                    self.last_esc_at = None;
                } else {
                    self.last_esc_at = Some(std::time::Instant::now());
                    if !self.input.is_empty() {
                        self.input.clear();
                        self.cursor = 0;
                    }
                }
            }
            KeyCode::Tab => {
                if self.completion.has_matches()
                    && let Some(item) = self.completion.complete()
                {
                    self.accept_completion(&item.insert.clone());
                    return None;
                }
                if let Some(suggestion) = self.own_visible_suggestion().map(str::to_owned) {
                    self.cursor = suggestion.len();
                    self.input = suggestion;
                    self.prompt_suggestion = None;
                    return None;
                }
            }
            KeyCode::Char(c) => {
                // Reset history navigation when typing
                self.history.reset_navigation();
                self.cursor = grapheme::insert_char(&mut self.input, self.cursor, c);

                // Trigger or update completion
                self.update_completion_state();
            }
            _ => {}
        }
        None
    }

    /// The scroll offset the last frame actually showed: the follow-bottom
    /// sentinel resolved, and a stale offset clamped to content that has
    /// since shrunk (resize, collapsed tool calls).
    #[must_use]
    pub fn effective_scroll(&self) -> usize {
        self.scroll.min(self.max_chat_scroll())
    }

    /// Largest scroll offset that still shows a full view of content.
    fn max_chat_scroll(&self) -> usize {
        self.content_height
            .load(Ordering::Relaxed)
            .saturating_sub(self.view_height.load(Ordering::Relaxed))
    }

    /// Scroll the chat view up by `lines`, leaving follow-bottom mode.
    ///
    /// When the content already fits the view there is nothing to scroll, so
    /// follow-bottom mode is preserved and new content keeps the view pinned
    /// to the bottom.
    pub(super) fn scroll_chat_up(&mut self, lines: usize) {
        let max_scroll = self.max_chat_scroll();
        if max_scroll == 0 {
            return;
        }
        // Clamp first: an offset left beyond the content (which shrank
        // since) would otherwise swallow scroll steps without moving.
        self.scroll = self.scroll.min(max_scroll).saturating_sub(lines);
    }

    /// Scroll the chat view down by `lines`, re-entering follow-bottom mode
    /// when the bottom is reached.
    pub(super) fn scroll_chat_down(&mut self, lines: usize) {
        if self.scroll == usize::MAX {
            return;
        }
        let next = self.scroll.saturating_add(lines);
        self.scroll = if next >= self.max_chat_scroll() {
            usize::MAX
        } else {
            next
        };
    }

    /// Lines to move for one page of keyboard scrolling.
    fn chat_scroll_page(&self) -> usize {
        self.view_height
            .load(Ordering::Relaxed)
            .saturating_sub(1)
            .max(1)
    }

    /// Apply a coalesced mouse-wheel scroll burst (`delta < 0` scrolls up,
    /// `delta > 0` scrolls down; each step moves 3 lines).
    #[allow(clippy::unnecessary_wraps)]
    pub(super) fn handle_mouse_scroll(
        &mut self,
        column: u16,
        row: u16,
        modifiers: KeyModifiers,
        delta: i32,
    ) -> AppResult<Option<SendAction>> {
        const SCROLL_STEP_LINES: usize = 3;

        self.hover = None;
        self.pointer_modifiers = KeyModifiers::NONE;
        if delta == 0 || self.new_year.animating() || !matches!(self.mode, AppMode::Chat) {
            return Ok(None);
        }
        let lines = usize::try_from(delta.unsigned_abs())
            .unwrap_or(usize::MAX)
            .saturating_mul(SCROLL_STEP_LINES);

        let over_sidebar = self
            .sidebar
            .area
            .contains(ratatui::layout::Position::new(column, row));
        if over_sidebar && self.sidebar.scrollable() {
            if delta < 0 {
                self.sidebar.scroll_up(lines);
            } else {
                self.sidebar.scroll_down(lines);
            }
            return Ok(None);
        }

        let in_chat = self.chat_area.is_empty()
            || self
                .chat_area
                .contains(ratatui::layout::Position::new(column, row));
        self.hover = in_chat.then_some((column, row));
        self.pointer_modifiers = if in_chat {
            super::ui::links::open_modifiers(modifiers)
        } else {
            KeyModifiers::NONE
        };
        if delta < 0 {
            self.scroll_chat_up(lines);
        } else {
            self.scroll_chat_down(lines);
        }
        let _ = self.refresh_host_open_modifiers();
        Ok(None)
    }

    #[allow(clippy::unnecessary_wraps)]
    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent) -> AppResult<Option<SendAction>> {
        if matches!(
            mouse.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ) {
            let delta = if mouse.kind == MouseEventKind::ScrollUp {
                -1
            } else {
                1
            };
            return self.handle_mouse_scroll(mouse.column, mouse.row, mouse.modifiers, delta);
        }

        self.hover = None;
        self.pointer_modifiers = KeyModifiers::NONE;
        // Any click ends the fireworks and is spent on that.
        if self.new_year.animating() {
            if matches!(mouse.kind, MouseEventKind::Down(_)) {
                self.new_year.stop();
            }
            return Ok(None);
        }
        match &self.mode {
            AppMode::Chat => {}
            AppMode::ImageView(_) => {
                // A click outside the displayed image closes the zoom view.
                if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                    let inside = self.image_view_area.is_some_and(|rect| {
                        rect.contains(ratatui::layout::Position::new(mouse.column, mouse.row))
                    });
                    if !inside {
                        self.mode = AppMode::Chat;
                        self.image_view_area = None;
                    }
                }
                return Ok(None);
            }
            _ => return Ok(None),
        }

        // Over the sidebar, a click folds or expands the row under the pointer.
        let over_sidebar = self
            .sidebar
            .area
            .contains(ratatui::layout::Position::new(mouse.column, mouse.row));
        if over_sidebar && mouse.kind == MouseEventKind::Up(MouseButton::Left) {
            if let Some(action) = self.sidebar.click_action(mouse.row) {
                self.trigger_sidebar_pr_action(action);
            }
            return Ok(None);
        }

        // Clicks and drags outside the chat column (the sidebar) select
        // nothing; an active drag continues clamping against the chat column edges.
        let dragging_selection =
            self.selection.is_some() && mouse.kind == MouseEventKind::Drag(MouseButton::Left);
        let in_chat = self.chat_area.is_empty()
            || self
                .chat_area
                .contains(ratatui::layout::Position::new(mouse.column, mouse.row));
        if !in_chat && !dragging_selection {
            return Ok(None);
        }
        self.hover = in_chat.then_some((mouse.column, mouse.row));
        self.pointer_modifiers = if in_chat {
            super::ui::links::open_modifiers(mouse.modifiers)
        } else {
            KeyModifiers::NONE
        };

        // Ctrl-click or Cmd-click (with Cmd tracked via host or Kitty modifier
        // state) opens the link under the pointer instead of starting a selection.
        // Only query live host modifiers when the pointer actually sits on a link.
        let hit = self.link_at_screen(mouse.column, mouse.row);
        let _ = self.refresh_host_open_modifiers_for(hit.is_some());
        let mut open_mouse = mouse;
        open_mouse.modifiers |= self.held_modifiers.as_key_modifiers() | self.host_open_modifiers;
        if super::ui::links::dispatch_click(self.link_opener.as_ref(), &open_mouse, hit.as_ref()) {
            self.selection = None;
            self.last_click = None;
            return Ok(None);
        }

        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let point = self.mouse_to_selection_point(mouse);
                if let Some(p) = point
                    && self.chat_layout.greeting_row() == Some(p.line)
                {
                    self.new_year.start();
                    self.selection = None;
                    return Ok(None);
                }
                // A click inside the composer moves the input caret to the
                // hit cell instead of starting a text selection.
                if let Some(p) = point
                    && let Some((start, rows)) = self.chat_layout.input_span()
                    && (start..start + rows).contains(&p.line)
                {
                    let column = usize::from(mouse.column.saturating_sub(self.chat_area.x));
                    let row = p.line - start;
                    self.cursor = super::ui::chat::caret_at_position(
                        &self.input,
                        &self.attachments,
                        self.chat_area.width,
                        row,
                        column,
                    );
                    self.selection = None;
                    return Ok(None);
                }
                let double_click = point.is_some_and(|p| {
                    self.last_click.is_some_and(|(at, last)| {
                        at.elapsed() <= DOUBLE_CLICK_WINDOW
                            && last.line == p.line
                            && self
                                .chat_layout
                                .plain_line(p.line)
                                .is_some_and(|line| same_click_spot(line, last.column, p.column))
                    })
                });
                if double_click {
                    // Second click at the same spot: select the word under
                    // the cursor instead of starting a point selection.
                    self.last_click = None;
                    self.selection = point.and_then(|p| {
                        self.chat_layout
                            .plain_line(p.line)
                            .and_then(|line| TextSelection::word_at(line, p))
                    });
                } else {
                    self.selection = point.map(|p| TextSelection {
                        anchor: p,
                        cursor: p,
                    });
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let next = self.mouse_to_selection_point(mouse);
                if let (Some(sel), Some(point)) = (&mut self.selection, next) {
                    sel.cursor = point;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.selection.as_ref().is_some_and(TextSelection::is_empty) {
                    self.selection = None;
                    let point = ratatui::layout::Position::new(mouse.column, mouse.row);
                    // A press/release without a drag is a click: open the
                    // zoom view when it lands on an image; otherwise remember
                    // it for double-click detection, then toggle the collapsed
                    // state of the tool call under the cursor.
                    if let Some(region) = self.image_regions.iter().find(|r| r.rect.contains(point))
                    {
                        self.last_click = None;
                        self.mode = AppMode::ImageView(ImageViewState {
                            key: region.key.clone(),
                            caption: region.caption.clone(),
                        });
                    } else {
                        self.last_click = self
                            .mouse_to_selection_point(mouse)
                            .map(|point| (Instant::now(), point));
                        if let Some(hit) = self.stage_at_screen(mouse.column, mouse.row) {
                            if hit.target.clickable
                                && let Some(req) = self
                                    .chat
                                    .select_pipeline_step(&hit.target.tool_id, hit.target.step)
                            {
                                self.fetch_pipeline_stage(req);
                            }
                        } else if let Some(point) = self.mouse_to_selection_point(mouse)
                            && let Some(region) = self
                                .chat_layout
                                .collapse_regions()
                                .into_iter()
                                .filter(|r| point.line >= r.start && point.line < r.end)
                                // The innermost span wins: a click inside an
                                // expanded "Worked for" member targets that
                                // inner region.
                                .min_by_key(|r| r.end - r.start)
                        {
                            self.chat.toggle_expanded(&region.element_id);
                        }
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Right) if self.copy_selection_to_clipboard() => {}
            _ => {}
        }

        Ok(None)
    }

    /// The link drawn at screen cell `(col, row)`.
    fn link_at_screen(&self, col: u16, row: u16) -> Option<super::ui::links::LinkHit> {
        let x = col.checked_sub(self.chat_area.x)?;
        let y = row.checked_sub(self.chat_area.y)?;
        let doc = (self.effective_scroll() + usize::from(y))
            .checked_sub(self.chat_layout.top_padding())?;
        self.chat_layout.link_at(doc, x)
    }

    /// The link under the pointer, if it is inside the chat column.
    pub(super) fn hovered_link(&self) -> Option<super::ui::links::LinkHit> {
        let (col, row) = self.hover?;
        self.link_at_screen(col, row)
    }

    /// Refresh cached live host open modifiers while hovering a link in a
    /// focused terminal; returns whether the state changed so the loop can
    /// redraw. Skips OS modifier queries when the pointer is not over a link.
    pub fn refresh_host_open_modifiers(&mut self) -> bool {
        let hovering_link = self.terminal_focused && self.hovered_link().is_some();
        self.refresh_host_open_modifiers_for(hovering_link)
    }

    fn refresh_host_open_modifiers_for(&mut self, hovering_link: bool) -> bool {
        let next = if self.terminal_focused && hovering_link {
            super::ui::links::open_modifiers(self.host_modifiers.open_modifiers())
        } else {
            KeyModifiers::NONE
        };
        let changed = next != self.host_open_modifiers;
        self.host_open_modifiers = next;
        changed
    }

    /// Whether `Cmd` or `Ctrl` is held so a hovered link should be underlined.
    #[must_use]
    pub(super) fn link_open_modifier_active(&self) -> bool {
        super::ui::links::has_open_modifier(
            self.held_modifiers.as_key_modifiers()
                | self.pointer_modifiers
                | self.host_open_modifiers,
        )
    }

    /// The pipeline stage drawn at screen cell `(col, row)`.
    fn stage_at_screen(&self, col: u16, row: u16) -> Option<super::ui::chat::StageHit> {
        let x = col.checked_sub(self.chat_area.x)?;
        let y = row.checked_sub(self.chat_area.y)?;
        let doc = (self.effective_scroll() + usize::from(y))
            .checked_sub(self.chat_layout.top_padding())?;
        self.chat_layout.stage_at(doc, x)
    }

    /// The pipeline stage under the pointer, if it is inside the chat column.
    pub(super) fn hovered_stage(&self) -> Option<super::ui::chat::StageHit> {
        let (col, row) = self.hover?;
        self.stage_at_screen(col, row)
    }

    fn mouse_to_selection_point(&self, mouse: MouseEvent) -> Option<SelectionPoint> {
        let rows = self.chat_layout.plain_len();
        if rows == 0 {
            return None;
        }

        let base_scroll = self.effective_scroll();
        let row = if self.chat_area.is_empty() {
            usize::from(mouse.row)
        } else {
            usize::from(
                mouse
                    .row
                    .saturating_sub(self.chat_area.y)
                    .min(self.chat_area.height.saturating_sub(1)),
            )
        };
        let col = usize::from(mouse.column.saturating_sub(self.chat_area.x));

        let raw_line = base_scroll.saturating_add(row);
        let line = raw_line.saturating_sub(self.chat_layout.top_padding());
        let line = line.min(rows.saturating_sub(1));
        let text = self.chat_layout.plain_line(line)?;
        let column = clamp_column_by_width(text, col);
        Some(SelectionPoint { line, column })
    }

    fn selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        if sel.is_empty() {
            return None;
        }
        let (start, end) = sel.normalized();

        let rows = self.chat_layout.plain_len();
        if rows == 0 || start.line >= rows {
            return None;
        }

        let end_line = end.line.min(rows.saturating_sub(1));
        let mut out = String::new();

        for line_idx in start.line..=end_line {
            let line = self.chat_layout.plain_line(line_idx).unwrap_or_default();
            // Selection columns are byte offsets on char boundaries of the
            // line; a stale one is rounded down to a boundary.
            let from = if line_idx == start.line {
                line.floor_char_boundary(start.column)
            } else {
                0
            };
            let to = if line_idx == end_line {
                line.floor_char_boundary(end.column)
            } else {
                line.len()
            };

            if let Some(selected) = line.get(from..to) {
                out.push_str(selected);
            }

            if line_idx != end_line {
                out.push('\n');
            }
        }

        if out.is_empty() { None } else { Some(out) }
    }

    /// Copy the selection on a blocking worker — arboard's clipboard write
    /// can stall the event loop. `true` when a selection existed and the
    /// copy was queued; the result arrives as `AppEvent::ClipboardCopied`.
    fn copy_selection_to_clipboard(&self) -> bool {
        let Some(text) = self.selected_text() else {
            return false;
        };
        let tx = self.event_tx.clone();
        // arboard's write is blocking I/O — a plain thread needs no
        // executor, which tests of the key path do not install.
        std::thread::spawn(move || {
            let osc52_ok = super::clipboard::copy_via_osc52(&text).is_ok();
            let html = super::clipboard::markdown_to_basic_html(&text);
            let arboard_ok = set_clipboard_html(&html, &text)
                .or_else(|_| set_clipboard_text(&text))
                .is_ok();
            let result = (osc52_ok || arboard_ok)
                .then_some(())
                .ok_or(TuiError::ClipboardCopyFailed);
            let _ = tx.try_send(AppEvent::ClipboardCopied(result));
        });
        true
    }

    /// Whether `/sandbox` is available for the current session: an active
    /// session with at least one conversation message.
    #[must_use]
    pub fn sandbox_available(&self) -> bool {
        self.session_manager.current().is_some() && self.chat.has_messages()
    }

    fn open_sandbox(&mut self) {
        let Some(session) = self.session_manager.current() else {
            self.chat
                .push_error("No active session — sandbox unavailable");
            self.scroll = usize::MAX;
            return;
        };
        if !self.chat.has_messages() {
            self.chat
                .push_error("No sandbox exists before the session has messages");
            self.scroll = usize::MAX;
            return;
        }
        let sandbox_dir = session.sandbox_dir.clone();
        let tx = self.event_tx.clone();
        spawn(async move {
            let outcome = blocking::unblock(move || open_sandbox_dir(&sandbox_dir)).await;
            if let Err(error) = outcome {
                let _ = tx.send(AppEvent::SandboxOpenFailed(error)).await;
            }
        })
        .detach();
    }

    /// Execute a slash command directly (from menu selection only).
    fn execute_slash_command(&mut self, command: SlashCommand) -> Option<SendAction> {
        match command {
            SlashCommand::Session => {
                self.session_view = super::state::SessionView::Recent;
                self.load_session_list();
                None
            }
            SlashCommand::Archive => {
                self.session_view = super::state::SessionView::Archive;
                self.load_session_list();
                None
            }
            SlashCommand::New => Some(SendAction::NewSession),
            SlashCommand::Chat => {
                self.session_manager
                    .set_launch(may_client::session::SessionLaunch::RepoLess);
                Some(SendAction::NewSession)
            }
            #[cfg(feature = "ui")]
            SlashCommand::Gui => {
                if let Some(client) = self.btw_daemon.clone() {
                    let tx = self.event_tx.clone();
                    let link_opener = self.link_opener.clone();
                    // `null` keeps the pinned `[daemon] port`; the daemon
                    // picks and pins a free one when none is pinned yet.
                    let path = match (
                        self.session_manager.current_profile_id(),
                        self.session_manager.current(),
                    ) {
                        (Some(profile), Some(session)) => {
                            format!("/p/{profile}/s/{}", session.id)
                        }
                        (Some(profile), None) => format!("/p/{profile}"),
                        (None, _) => String::new(),
                    };
                    spawn(async move {
                        let result = async {
                            let bound: may_client::daemon::types::LocalListenerResponse = client
                                .put(
                                    "/api/daemon/local-listener",
                                    &serde_json::json!({ "port": null }),
                                )
                                .await
                                .map_err(|error| error.reason())?;
                            let url = format!("http://127.0.0.1:{}{path}", bound.port);
                            link_opener.open(&url);
                            Ok::<_, String>(format!("Web UI: {url}"))
                        }
                        .await;
                        let _ = tx
                            .send(AppEvent::Status(match result {
                                Ok(message) => message,
                                Err(error) => error,
                            }))
                            .await;
                    })
                    .detach();
                    self.set_status("Opening the web UI…");
                } else {
                    self.set_status("The daemon is not attached");
                }
                None
            }
            SlashCommand::Profile => {
                if self.profiles.len() > 1 {
                    self.profile_selected = self
                        .profiles
                        .iter()
                        .position(|p| Some(p.id.as_str()) == self.current_profile_id.as_deref())
                        .unwrap_or(0);
                    self.mode = AppMode::ProfileSelect;
                } else {
                    self.session_view = super::state::SessionView::Recent;
                    self.load_session_list();
                }
                None
            }
            SlashCommand::Sandbox => {
                self.open_sandbox();
                None
            }
            SlashCommand::Help => {
                self.help_scroll = 0;
                self.mode = AppMode::Help;
                None
            }
            SlashCommand::Config => {
                self.config_state = ConfigState::default();
                self.config_state.load_providers(&self.config);
                self.mode = AppMode::Config;
                None
            }
            SlashCommand::Model => self.open_model_select(""),
            SlashCommand::Effort => {
                self.open_session_effort_select();
                None
            }
            SlashCommand::Rewind => {
                if self.processing {
                    self.chat
                        .push_notice("Wait for the current turn to finish before rewinding");
                } else if !self.open_rewind_picker() {
                    self.chat.push_notice("No prompts to rewind to");
                }
                None
            }
            SlashCommand::Jobs => {
                self.open_jobs();
                None
            }
            SlashCommand::Bot => {
                self.open_bots();
                None
            }
            SlashCommand::Questions => Some(SendAction::OpenQuestions),
            SlashCommand::Btw => {
                self.open_btw();
                None
            }
            SlashCommand::Progress => {
                self.open_progress();
                None
            }
            SlashCommand::ResumeClaude => {
                self.open_resume_picker();
                None
            }
            SlashCommand::ImportClaude => Some(SendAction::RulesImport(
                may_client::session::import::ForeignAgent::Claude,
            )),
            SlashCommand::ImportCodex => Some(SendAction::RulesImport(
                may_client::session::import::ForeignAgent::Codex,
            )),
            SlashCommand::Connect => {
                self.open_connect_picker();
                None
            }
            SlashCommand::Login => {
                self.login_selected = 0;
                self.mode = AppMode::Login;
                None
            }
            SlashCommand::ResumeCodex | SlashCommand::Secret | SlashCommand::Truman => {
                // These take arguments — leave the command in the input so
                // the user can type them, rather than executing now.
                self.input = format!("{} ", command.name());
                self.cursor = self.input.len();
                None
            }
            SlashCommand::Quit => self.request_quit(),
            SlashCommand::Compact => Some(SendAction::Compact(None)),
            SlashCommand::Recap => Some(SendAction::Recap),
            SlashCommand::Orchestrator => Some(SendAction::ToggleOrchestrator),
            SlashCommand::Fusion => self.fusion_toggle_or_picker(),
            SlashCommand::Yolo => Some(SendAction::ToggleYolo),
            SlashCommand::MemoryOff => Some(SendAction::MemoryOff),
            SlashCommand::Sleep => Some(SendAction::Sleep),
            SlashCommand::SleepOff => Some(SendAction::Wake),
            SlashCommand::Context => Some(SendAction::ContextReport),
            SlashCommand::Usage => Some(SendAction::UsageReport),
            SlashCommand::ContextDump => Some(SendAction::ContextDump),
            SlashCommand::Bug => Some(SendAction::BugReport),
            SlashCommand::Mcp => {
                self.mode = AppMode::McpManage;
                None
            }
            SlashCommand::Ssh => {
                self.mode = AppMode::SshManage;
                None
            }
            SlashCommand::Cloud => {
                self.cloud_login = None;
                self.mode = AppMode::CloudManage;
                None
            }
            SlashCommand::Permission => {
                self.open_permission_gate();
                None
            }
            SlashCommand::Skill => {
                let tx = self.event_tx.clone();
                let may_dir = self.session_manager.may_dir().to_path_buf();
                let profile_id = self
                    .session_manager
                    .current_profile_id()
                    .map(ToOwned::to_owned)
                    .expect("session manager must always have a current profile");
                spawn(async move {
                    let home_paths = may_protocol::session_layout::MayHomePaths::new(may_dir);
                    let manager = may_client::skill::SkillManager::from_profile_home(
                        &home_paths.profile_home(profile_id.as_str()),
                    );
                    let result = manager.list_skills().await;
                    let _ = tx
                        .send(AppEvent::SkillsLoaded(result.map_err(TuiError::from)))
                        .await;
                })
                .detach();
                self.set_status("Loading skills...");
                None
            }
        }
    }

    /// Queue a paste result that becomes an attachment (a large terminal
    /// paste already accepted for the input path).
    pub fn enqueue_paste_result(&mut self, result: Result<ClipboardPasteResult, TuiError>) {
        self.pending_paste_results
            .push_back(PendingPaste::Attachment(result));
    }

    /// Queue a Ctrl+V clipboard read. Clipboard text follows the
    /// terminal-paste path — the focused input when it fits, an attachment
    /// when large — while images always attach.
    pub fn enqueue_clipboard_result(&mut self, result: Result<ClipboardPasteResult, TuiError>) {
        let paste = match result {
            Ok(result) => match result.into_parts() {
                (None, Some(text)) => PendingPaste::Input(text),
                (image, text) => {
                    PendingPaste::Attachment(Ok(ClipboardPasteResult::from_parts(image, text)))
                }
            },
            Err(error) => PendingPaste::Attachment(Err(error)),
        };
        self.pending_paste_results.push_back(paste);
    }

    /// Dequeue the next pending paste.
    pub fn dequeue_pending_paste(&mut self) -> Option<PendingPaste> {
        self.pending_paste_results.pop_front()
    }

    /// Check if any attachment jobs are still pending.
    pub const fn has_pending_attachments(&self) -> bool {
        self.pending_attachment_jobs > 0 || !self.pending_paste_results.is_empty()
    }

    /// Apply a queued paste to the UI.
    ///
    /// A paste that cannot be applied (the attachment fails to save, a
    /// manager is missing) is logged and shown as an error in the chat; the
    /// client keeps running.
    pub async fn handle_pending_paste(&mut self, paste: PendingPaste) {
        match paste {
            PendingPaste::Input(text) => {
                // Clear the "Reading clipboard..." notice: attachment-bound
                // pastes replace it with their own status, text into an
                // input leaves none behind.
                self.status = None;
                self.handle_bracketed_paste(text);
            }
            PendingPaste::Attachment(result) => {
                if let Err(error) = self.handle_paste_result(result).await {
                    tracing::warn!(%error, "failed to apply a paste");
                    self.status = None;
                    self.chat.push_error(&format!("Paste failed: {error}"));
                }
            }
        }
    }

    /// Handle a completed paste result bound for an attachment (clipboard
    /// image or large pasted text).
    ///
    /// # Errors
    ///
    /// Returns [`TuiError::MissingImageManager`] or [`TuiError::MissingTextManager`]
    /// when the corresponding attachment manager is not initialized, an error from
    /// saving the pasted content, or [`TuiError::EmptyPasteResult`] when the paste
    /// result contains neither image nor text.
    async fn handle_paste_result(
        &mut self,
        result: Result<ClipboardPasteResult, TuiError>,
    ) -> AppResult<()> {
        let result = match result {
            Ok(result) => result,
            Err(e) => {
                self.set_status(format!("Clipboard paste failed: {e}"));
                return Ok(());
            }
        };

        if result.is_empty() {
            self.set_status("Clipboard is empty");
            return Ok(());
        }

        let (image, text) = result.into_parts();
        if let Some(image) = image {
            let manager = self
                .image_manager
                .as_mut()
                .ok_or(TuiError::MissingImageManager)?;
            let path = manager.save(&image).await?;
            self.attachments.push(Attachment::Image {
                path,
                data: image.data,
            });
            self.set_status("Image attached");
            return Ok(());
        }

        if let Some(text) = text {
            let text = pasted_text::normalize_line_endings(text);
            // Pastes up to INLINE_PASTE_CHAR_LIMIT insert directly into the
            // composer (multiline included); longer pastes attach first, and
            // pasting the exact same text again inlines it up to
            // REPASTE_INLINE_CHAR_LIMIT.
            if !matches!(self.mode, AppMode::Chat) || pasted_text::fits_inline(&text) {
                self.handle_bracketed_paste(text);
                return Ok(());
            }
            if let Some(index) = self.find_matching_pasted_attachment(&text) {
                if pasted_text::can_repaste_inline(&text) {
                    if let Some(path) = self.remove_pasted_attachment(index)
                        && let Err(error) = async_fs::remove_file(&path).await
                        && error.kind() != std::io::ErrorKind::NotFound
                    {
                        tracing::debug!(
                            path = %path.display(),
                            %error,
                            "failed to remove inlined paste file"
                        );
                    }
                    self.insert_chat_inline_paste(&text);
                    self.set_status("Pasted inline");
                    return Ok(());
                }
                self.set_status(STATUS_TEXT_ALREADY_ATTACHED);
                return Ok(());
            }
            let saved_path = if pasted_text::is_large(&text) {
                let manager = self
                    .text_manager
                    .as_mut()
                    .ok_or(TuiError::MissingTextManager)?;
                Some(manager.save(&text).await?)
            } else {
                None
            };
            let status = if pasted_text::can_repaste_inline(&text) {
                STATUS_TEXT_ATTACHED_REPASTE
            } else {
                STATUS_TEXT_ATTACHED
            };

            self.attachments.push(Attachment::PastedText {
                content: text,
                saved_path,
            });
            self.set_status(status);
            return Ok(());
        }

        Err(TuiError::EmptyPasteResult)
    }

    /// Handle paste (Ctrl+V) - check for image or text in clipboard. The
    /// resolved result is queued via [`App::enqueue_clipboard_result`].
    fn handle_paste(&mut self) {
        if self.clipboard_rx.is_some() {
            self.set_status("Clipboard paste already in progress");
            return;
        }

        let (tx, rx) = async_channel::bounded(1);
        self.clipboard_rx = Some(rx);
        self.pending_attachment_jobs = self.pending_attachment_jobs.saturating_add(1);
        self.set_status("Reading clipboard...");

        spawn(async move {
            let result = match unblock(read_clipboard).await {
                Ok(paste) => {
                    let (image, text) = paste.into_parts();
                    if let Some(image) = image {
                        Ok(ClipboardPasteResult::image(image))
                    } else if let Some(text) = text {
                        if let Some(url) = is_image_url(&text) {
                            match download_image(&url).await {
                                Ok(image) => Ok(ClipboardPasteResult::image(image)),
                                Err(crate::clipboard::ImageError::NotImage(_)) => {
                                    Ok(ClipboardPasteResult::text(text))
                                }
                                Err(error) => Err(TuiError::from(error)),
                            }
                        } else {
                            Ok(ClipboardPasteResult::text(text))
                        }
                    } else {
                        Ok(ClipboardPasteResult::empty())
                    }
                }
                Err(e) => Err(TuiError::from(e)),
            };

            let _ = tx.send(result).await;
        })
        .detach();
    }

    /// Submit the input as a bash-mode command: strip `!`, run it in may's
    /// environment, and show a running terminal block for it.
    fn submit_bash(&mut self) -> Option<SendAction> {
        let command = self.input[1..].trim().to_string();
        if command.is_empty() {
            self.input.clear();
            self.cursor = 0;
            return None;
        }
        // Without the stored secrets nothing can be masked: the command is
        // neither run nor recorded, and stays in the input.
        let secrets = match &self.secrets {
            Ok(secrets) => secrets.clone(),
            Err(error) => {
                self.chat.push_error(&error.to_string());
                return None;
            }
        };
        self.input.clear();
        self.cursor = 0;
        let (masked, had_secret) = secrets.mask(&self.secret_patterns, &command);
        self.history.push(format!("! {masked}"));
        self.history.save();
        if had_secret {
            self.chat.push_notice(may_config::secrets::SECRET_WARNING);
        }

        let id = format!("bash-{}", may_protocol::id::new());
        self.chat.push_tool(
            id.clone(),
            ToolDisplay::Terminal {
                description: String::new(),
                command: format!("! {masked}"),
                mode: aither_sandbox::SandboxMode::Unsandboxed,
                location: None,
                interpreter: aither_sandbox::Interpreter::Shell,
                reading: None,
                card: None,
                status: super::ui::chat::ToolStatus::Running,
                output: None,
                diffs: Vec::new(),
                pinned: None,
            },
        );
        self.scroll = usize::MAX;
        Some(SendAction::RunBash {
            call_id: id,
            command,
            secrets,
        })
    }

    /// Parse `/secret KEY VALUE` and store it in the OS keychain. The value
    /// is cleared from the input without touching input history or the
    /// transcript.
    fn submit_secret(&mut self) -> Option<SendAction> {
        let line = std::mem::take(&mut self.input);
        self.cursor = 0;
        let rest = line.trim_start()["/secret".len()..].trim();
        let Some((key, value)) = rest.split_once(char::is_whitespace) else {
            self.chat
                .push_error("usage: /secret KEY VALUE — stores VALUE in the OS keychain");
            return None;
        };
        let key = key.trim();
        let value = value.trim();
        if key.is_empty() || value.is_empty() {
            self.chat
                .push_error("usage: /secret KEY VALUE — stores VALUE in the OS keychain");
            return None;
        }
        Some(SendAction::StoreSecret {
            key: key.to_string(),
            value: value.to_string(),
        })
    }

    /// Run Fusion's bare-command behavior: an active session leaves Fusion,
    /// a configured default enables it directly, and otherwise the sidekick
    /// model picker supplies the missing choice.
    fn fusion_toggle_or_picker(&mut self) -> Option<SendAction> {
        if self.session_runtime.execution_mode.is_fusion()
            || self.config.experimental.fusion_sidekick_model.is_some()
        {
            return Some(SendAction::ToggleFusion(None));
        }
        self.open_fusion_model_select("");
        None
    }

    /// Prepare a message for sending, returning the action.
    fn prepare_message(&mut self, delivery_mode: PendingUserMessageMode) -> Option<SendAction> {
        // Without a configured model a message can never reach an agent —
        // keep the TUI (and the draft) alive and point at `/config` instead
        // of letting the send fail downstream. Slash commands and bash mode
        // need no model and always go through.
        let text = self.input.trim();
        if !self.is_configured()
            && !text.is_empty()
            && !text.starts_with('/')
            && !text.starts_with('!')
        {
            self.chat.push_error(
                "No model is configured — open /config to add a provider and pick a model.",
            );
            self.set_status("Configure a model with /config");
            return None;
        }

        // Add to history before clearing (only if non-empty and not just whitespace)
        if !self.input.trim().is_empty() {
            self.history.push(self.input.clone());
            self.history.save();
        }

        let content = std::mem::take(&mut self.input);
        let attachments = std::mem::take(&mut self.attachments);
        self.cursor = 0;
        let trimmed = content.trim();
        if trimmed == SlashCommand::Context.name() && attachments.is_empty() {
            return Some(SendAction::ContextReport);
        }
        if trimmed == SlashCommand::ContextDump.name() && attachments.is_empty() {
            return Some(SendAction::ContextDump);
        }
        if trimmed == SlashCommand::Bug.name() && attachments.is_empty() {
            return Some(SendAction::BugReport);
        }
        if trimmed == SlashCommand::Sandbox.name() && attachments.is_empty() {
            self.open_sandbox();
            return None;
        }
        if let Some(rest) = trimmed.strip_prefix(SlashCommand::Compact.name())
            && attachments.is_empty()
        {
            let focus = rest.trim();
            if focus.is_empty() {
                return Some(SendAction::Compact(None));
            }
            return Some(SendAction::Compact(Some(focus.to_string())));
        }
        if let Some(rest) = trimmed.strip_prefix(SlashCommand::Fusion.name())
            && attachments.is_empty()
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            let arg = rest.trim();
            if arg.is_empty() {
                return self.fusion_toggle_or_picker();
            }
            if arg.eq_ignore_ascii_case("model") {
                return self.open_fusion_model_select("");
            }
            if arg.eq_ignore_ascii_case("off") || arg.eq_ignore_ascii_case("standard") {
                return Some(SendAction::ToggleFusion(Some(arg.to_ascii_lowercase())));
            }
            if arg
                .parse::<may_protocol::model_selector::ModelSelector>()
                .is_ok()
            {
                return Some(SendAction::ToggleFusion(Some(arg.to_string())));
            }
            return self.open_fusion_model_select(arg);
        }
        if let Some(rest) = trimmed.strip_prefix(SlashCommand::Truman.name())
            && attachments.is_empty()
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            let arg = rest.trim();
            if arg.is_empty() {
                if let Some(truman) = &self.session_runtime.truman {
                    self.chat.push_notice(&format!(
                        "Truman mode active (model: {}, effort: {}): {} — use `/truman off` to disable, `/truman model` to switch model, or `/truman effort` to adjust effort",
                        truman.model,
                        may_protocol::model_selector::reasoning_effort_label(
                            truman
                                .effort
                                .or(self.config.experimental.truman_effort)
                                .unwrap_or(may_protocol::truman::DEFAULT_TRUMAN_EFFORT),
                        ),
                        truman.prompt
                    ));
                } else {
                    self.chat.push_notice(
                        "Usage: /truman <prompt> | /truman model | /truman effort | /truman off",
                    );
                }
                return None;
            }
            if arg.eq_ignore_ascii_case("off") {
                return Some(SendAction::DisableTruman);
            }
            if arg.eq_ignore_ascii_case("model") {
                self.open_truman_model_select(None);
                return None;
            }
            if arg.eq_ignore_ascii_case("effort") {
                self.open_truman_effort_select();
                return None;
            }
            if let Some(model) = &self.config.experimental.truman_model {
                return Some(SendAction::EnableTruman {
                    prompt: arg.to_string(),
                    model: model.to_string(),
                });
            }
            self.open_truman_model_select(Some(arg.to_string()));
            return None;
        }
        if attachments.is_empty()
            && let Some(source) = [
                may_client::session::import::ForeignAgent::Claude,
                may_client::session::import::ForeignAgent::Codex,
            ]
            .into_iter()
            .find(|source| trimmed == source.rules_command())
        {
            return Some(SendAction::RulesImport(source));
        }
        for (cmd, source) in [
            (
                SlashCommand::ResumeCodex.name(),
                may_client::session::import::ForeignAgent::Codex,
            ),
            (
                SlashCommand::ResumeClaude.name(),
                may_client::session::import::ForeignAgent::Claude,
            ),
        ] {
            if trimmed == cmd || trimmed.starts_with(&format!("{cmd} ")) {
                let query = trimmed[cmd.len()..].trim().to_string();
                if query.is_empty() && source == may_client::session::import::ForeignAgent::Claude {
                    self.open_resume_picker();
                    return None;
                }
                return Some(SendAction::ResumeImport { source, query });
            }
        }
        // `/connect` opens the picker; `/connect <command> [args…]` connects
        // that command directly.
        if attachments.is_empty()
            && let Some(rest) = trimmed.strip_prefix(SlashCommand::Connect.name())
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            if rest.trim().is_empty() {
                self.open_connect_picker();
            } else {
                match super::connect::parse_custom(rest) {
                    Ok((command, args)) => self.connect_custom(command, args),
                    Err(message) => self.chat.push_error(&format!("/connect: {message}")),
                }
            }
            return None;
        }
        // `/model` opens the picker and `/model <query>` searches it —
        // either way the line is a command, never a message to the agent.
        if attachments.is_empty()
            && let Some(rest) = trimmed.strip_prefix(SlashCommand::Model.name())
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return self.open_model_select(rest.trim());
        }
        // `/btw` opens the side-question overlay and `/btw <question>`
        // asks it at once — either way the line is a command, never a
        // message to the agent.
        if attachments.is_empty()
            && let Some(rest) = trimmed.strip_prefix(SlashCommand::Btw.name())
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            let question = rest.trim();
            self.open_btw();
            if !question.is_empty()
                && let AppMode::Btw(state) = &mut self.mode
            {
                state.input = question.to_string();
                self.submit_btw();
            }
            return None;
        }
        // `/new <owner/repo|path>` starts the next session directly on that
        // repository, like `may --repo`; plain `/new` is handled by the menu.
        if attachments.is_empty()
            && let Some(rest) = trimmed.strip_prefix(SlashCommand::New.name())
            && rest.starts_with(char::is_whitespace)
            && !rest.trim().is_empty()
        {
            self.session_manager
                .set_launch(may_client::session::SessionLaunch::Repo(
                    rest.trim().to_string(),
                ));
            return Some(SendAction::NewSession);
        }
        // `/login` opens the picker; `/login quotio` starts that local
        // connection flow directly. Either way the line is a command, never
        // a message to the agent.
        if attachments.is_empty()
            && let Some(rest) = trimmed.strip_prefix(SlashCommand::Login.name())
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            let provider = rest.trim();
            if provider.is_empty() {
                self.login_selected = 0;
                self.mode = AppMode::Login;
            } else if provider.eq_ignore_ascii_case("quotio") {
                self.auth_return = AuthReturn::Chat;
                return Some(SendAction::StartQuotioAuth);
            } else {
                self.chat.push_error("Usage: /login [quotio]");
            }
            return None;
        }
        // `/progress` is a side request too: never a message to the agent.
        if attachments.is_empty()
            && let Some(rest) = trimmed.strip_prefix(SlashCommand::Progress.name())
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            self.open_progress();
            return None;
        }

        let msg = PendingMessage {
            id: None,
            content,
            hidden_context_xml: None,
            attachments,
            queued_at: jiff::Timestamp::now(),
            delivery_mode,
            display: None,
        };

        if self.processing {
            Some(SendAction::EnqueuePending(msg))
        } else {
            Some(SendAction::Send(msg))
        }
    }

    /// The daemon withdrew the latest turn, stopped before any tool call or
    /// response text: its message and the turn's markers leave the chat.
    /// The client that sent it gets its text and attachments back in the
    /// input — the usual "I sent a typo" recovery. The session history is
    /// reloaded without the message.
    pub fn withdraw_turn(&mut self, content: String, own: bool) {
        let attachments = self.chat.withdraw_last_prompt(&content);
        if own {
            self.cursor = content.len();
            self.input = content;
            self.attachments = attachments.unwrap_or_default();
        }
    }

    /// Puts a withdrawn pending `steer` message back into the input box so the
    /// user can edit or cancel it without losing any draft already typed.
    pub fn restore_withdrawn_steer(&mut self, steer: PendingMessage) {
        if self.input.is_empty() {
            self.input = steer.content;
        } else if !steer.content.is_empty() {
            self.input = format!("{}\n{}", steer.content, self.input);
        }
        self.cursor = self.input.len();
        if !steer.attachments.is_empty() {
            let mut restored = steer.attachments;
            restored.append(&mut self.attachments);
            self.attachments = restored;
        }
        self.prompt_suggestion = None;
        self.update_completion_state();
    }

    /// Called when starting to process a message.
    pub fn start_processing(&mut self, msg: &PendingMessage) {
        self.processing = true;
        self.turn_started_at = Some(std::time::Instant::now());
        self.thinking_start = None;
        self.activity_phase =
            crate::ui::chat::ActivityPhase::Stage(may_client::client::TurnStage::Preparing);
        self.decode_meter.reset();

        // Add user message to chat; the persisted row was appended last,
        // so it sits at the end of session history. A bash-mode run already
        // rendered its own terminal block, so it skips the user bubble.
        if msg.display.is_none() {
            let history_index = self.session_manager.current().map_or(0, |session| {
                session.history.messages().len().saturating_sub(1)
            });
            self.chat
                .push_user(&msg.content, msg.attachments.clone(), history_index);
        }

        // Scroll to bottom
        self.scroll = usize::MAX;
        self.input_visible = true;
    }

    /// Times the running turn from `started_at`, when the daemon started it,
    /// instead of from this client's first sight of it.
    pub fn set_turn_started_at(&mut self, started_at: jiff::Timestamp) {
        let elapsed = jiff::Timestamp::now()
            .duration_since(started_at)
            .unsigned_abs();
        let now = std::time::Instant::now();
        self.turn_started_at = Some(now.checked_sub(elapsed).unwrap_or(now));
    }

    /// Working directory for the status bar: the absolute path with the
    /// user home shown as `~` (component-wise, so `~/foo2` is not mistaken
    /// for home).
    pub fn cwd_label(&self) -> String {
        crate::home_dir()
            .and_then(|home| {
                self.cwd.strip_prefix(home).ok().map(|rest| {
                    if rest.as_os_str().is_empty() {
                        "~".to_string()
                    } else {
                        format!("~/{}", rest.display())
                    }
                })
            })
            .unwrap_or_else(|| self.cwd.display().to_string())
    }

    /// Re-read the session's canonical `tasks.md` off the UI loop and send
    /// [`AppEvent::TodosLoaded`] to update the inline todo block. The sidebar's
    /// task tree and PR list refresh from the daemon alongside.
    fn spawn_refresh_todos(&mut self) {
        self.request_sidebar_tasks();
        self.request_sidebar_prs();
        let Some(session) = self
            .session_manager
            .current()
            .filter(|session| session.persisted)
        else {
            return;
        };
        let session_id = session.id.as_str().to_string();
        let paths = self
            .session_manager
            .store()
            .session_paths(session.id.as_str(), session.profile_id.as_deref());
        let tx = self.event_tx.clone();
        spawn(async move {
            match paths.tasks_content().await {
                Ok(content) => {
                    let rows =
                        may_protocol::task_rows::task_rows(content.as_deref().unwrap_or_default());
                    let _ = tx.send(AppEvent::TodosLoaded { session_id, rows }).await;
                }
                Err(error) => {
                    tracing::warn!(error = %error, "failed to read session tasks.md");
                }
            }
        })
        .detach();
    }

    /// Fetch the current session's PRs for the sidebar from the daemon
    /// (`GET /api/sessions/{id}/prs`); the answer arrives as
    /// [`AppEvent::SidebarPrs`]. Unpersisted sessions have no daemon PRs.
    pub fn request_sidebar_prs(&mut self) {
        let Some(session_id) = self
            .session_manager
            .current()
            .filter(|session| session.persisted)
            .map(|session| session.id.as_str().to_string())
        else {
            self.sidebar.prs.clear();
            return;
        };
        let Some(client) = self.btw_daemon.clone() else {
            return;
        };
        let path = may_client::client::session_path(&session_id, "/prs");
        let tx = self.event_tx.clone();
        spawn(async move {
            match client.get::<Vec<may_client::client::WirePr>>(&path).await {
                Ok(prs) => {
                    let _ = tx.send(AppEvent::SidebarPrs { session_id, prs }).await;
                }
                Err(error) => {
                    tracing::debug!(%error, "sidebar: failed to fetch PRs");
                }
            }
        })
        .detach();
    }

    fn trigger_sidebar_pr_action(&self, action: crate::sidebar::SidebarPrAction) {
        let Some(client) = self.btw_daemon.clone() else {
            return;
        };
        let (pr_id, op) = match action {
            crate::sidebar::SidebarPrAction::Merge(id) => (id, "merge"),
            crate::sidebar::SidebarPrAction::Close(id) => (id, "close"),
        };
        let session_id = self
            .session_manager
            .current()
            .map_or_default(|session| session.id.as_str().to_string());
        let tx = self.event_tx.clone();
        spawn(async move {
            let path = format!("/api/prs/{pr_id}/{op}");
            match client
                .post::<_, may_client::daemon::types::ApiPr>(&path, &serde_json::json!({}))
                .await
            {
                Ok(_) => {
                    let _ = tx.send(AppEvent::PrsInvalidated).await;
                }
                Err(error) => {
                    let _ = tx
                        .send(AppEvent::Warning {
                            session_id,
                            message: format!("Failed to {op} PR: {error}"),
                        })
                        .await;
                }
            }
        })
        .detach();
    }

    /// Fetch the current session's `tasks.md` for the sidebar from the
    /// daemon (`GET /api/sessions/{id}/tasks`); the answer arrives as
    /// [`AppEvent::SidebarTasks`]. Without a daemon the session's file is
    /// read directly.
    pub fn request_sidebar_tasks(&mut self) {
        let Some(session) = self
            .session_manager
            .current()
            .filter(|session| session.persisted)
        else {
            self.sidebar.reset();
            return;
        };
        let session_id = session.id.as_str().to_string();
        if self.sidebar.session_id.as_deref() != Some(session_id.as_str()) {
            // A switched session never shows the previous one's tasks.
            self.sidebar.reset();
        }
        let tx = self.event_tx.clone();
        let daemon = self.btw_daemon.clone();
        let paths = self
            .session_manager
            .store()
            .session_paths(session.id.as_str(), session.profile_id.as_deref());
        spawn(async move {
            #[derive(serde::Deserialize)]
            struct TasksPayload {
                #[serde(default)]
                content: String,
            }
            let content = match &daemon {
                Some(client) => match client
                    .get::<TasksPayload>(&may_client::client::session_path(&session_id, "/tasks"))
                    .await
                {
                    Ok(payload) => Some(payload.content).filter(|content| !content.is_empty()),
                    Err(error) => {
                        tracing::debug!(%error, "sidebar: failed to fetch tasks.md");
                        return;
                    }
                },
                None => match paths.tasks_content().await {
                    Ok(content) => content,
                    Err(error) => {
                        tracing::debug!(%error, "sidebar: failed to read tasks.md");
                        return;
                    }
                },
            };
            let title = match &daemon {
                Some(client) => client
                    .get::<may_client::client::WireSession>(&format!("/api/sessions/{session_id}"))
                    .await
                    .ok()
                    .map(|session| session.title),
                None => None,
            };
            let _ = tx
                .send(AppEvent::SidebarTasks {
                    session_id,
                    content,
                    title,
                })
                .await;
        })
        .detach();
    }

    /// Look up the issues `numbers` in the session's issue store (its
    /// backend is chosen by `workspace.toml`, as for the agent); the result
    /// arrives as [`AppEvent::SidebarIssues`].
    pub fn request_issue_lookups(&self, session_id: String, numbers: Vec<i64>) {
        if numbers.is_empty() {
            return;
        }
        let Some(client) = self.btw_daemon.clone() else {
            return;
        };
        let tx = self.event_tx.clone();
        spawn(async move {
            let issues: Vec<super::sidebar::IssueBrief> = match client
                .post::<_, Vec<super::sidebar::IssueBrief>>(
                    &format!("/api/sessions/{session_id}/issues/lookup"),
                    &serde_json::json!({ "numbers": numbers }),
                )
                .await
            {
                Ok(issues) => issues,
                Err(error) => {
                    tracing::debug!(%error, "sidebar: issue lookup failed");
                    Vec::new()
                }
            };
            let _ = tx
                .send(AppEvent::SidebarIssues { session_id, issues })
                .await;
        })
        .detach();
    }

    /// Show a tool call that started — live or replayed from history.
    fn show_tool_start(&mut self, id: String, kind: ToolStartKind) {
        let display = self.tool_start_display(kind);
        self.chat.upsert_tool_display(id, display);
    }

    /// Show the result of the tool call `id` — live or replayed from history.
    fn show_tool_end(&mut self, id: &str, result: &aither_core::llm::ToolResult) {
        match parse_tool_end(result) {
            ToolEndKind::Output(out) => {
                let image = out
                    .image
                    .or_else(|| self.imagine_result_image(id, &out.text));
                let status = out.failure.map_or(
                    super::ui::chat::ToolStatus::Done,
                    super::ui::chat::ToolStatus::Failed,
                );
                self.chat
                    .update_tool_with_output(id, status, Some(out.text.as_str()));
                if let Some(pid) = out.pid {
                    self.chat.set_tool_pid(id, pid);
                    if !self.pipelines.is_empty() {
                        self.chat.sync_pipelines(&self.pipelines);
                    }
                }
                if let Some(image) = image
                    && let Some(image) = self.install_tool_image(id, image)
                {
                    self.chat.set_tool_image(id, image);
                }
            }
            ToolEndKind::Error(err) => {
                self.chat.update_tool_with_output(
                    id,
                    super::ui::chat::ToolStatus::Failed(err),
                    None,
                );
            }
        }
    }

    /// Map a parsed tool-call start into its stream display. Shared by the
    /// canonical `ToolCallStart` path and the progressive `ToolCallDelta`
    /// projection — a partial parse only differs in fields still empty.
    fn tool_start_display(&self, kind: ToolStartKind) -> ToolDisplay {
        match kind {
            ToolStartKind::Terminal {
                description,
                script,
                mode,
                location,
                interpreter,
            } => ToolDisplay::Terminal {
                description,
                command: script,
                mode,
                location,
                interpreter,
                // The daemon's reading arrives right after the start.
                reading: None,
                card: None,
                status: super::ui::chat::ToolStatus::Running,
                output: None,
                diffs: Vec::new(),
                pinned: None,
            },
            ToolStartKind::Stdin { pid, input } => {
                let mut detail: Vec<String> = Vec::new();
                if let Some(target) = self.resolve_job_label(pid) {
                    detail.push(format!("→ {target}"));
                }
                if input.lines().count() > 1 {
                    detail.extend(input.lines().map(str::to_string));
                }
                ToolDisplay::Action {
                    chip: "stdin".to_string(),
                    summary: input.lines().next().unwrap_or_default().to_string(),
                    detail,
                    status: super::ui::chat::ToolStatus::Running,
                    output: None,
                    pinned: None,
                }
            }
            ToolStartKind::JobControl { action, pid } => ToolDisplay::Action {
                chip: action.chip().to_string(),
                summary: self
                    .resolve_job_label(pid)
                    .or_else(|| pid.map(|id| format!("PID {id}")))
                    .unwrap_or_else(|| "background job".to_string()),
                detail: Vec::new(),
                status: super::ui::chat::ToolStatus::Running,
                output: None,
                pinned: None,
            },
            ToolStartKind::Malformed {
                name,
                arguments,
                error,
            } => {
                let mut detail = vec![format!("invalid arguments: {error}")];
                detail.extend(pretty_arguments(&arguments));
                ToolDisplay::Action {
                    chip: name,
                    summary: "invalid arguments".to_string(),
                    detail,
                    status: super::ui::chat::ToolStatus::Failed(format!(
                        "invalid arguments: {error}"
                    )),
                    output: None,
                    pinned: None,
                }
            }
            ToolStartKind::Generic {
                name,
                summary,
                arguments,
            } => ToolDisplay::Action {
                // A compaction takes no arguments and has nothing to expand.
                detail: if name == super::agent_event_adapter::COMPACT_TOOL {
                    Vec::new()
                } else {
                    pretty_arguments(&arguments)
                },
                chip: name,
                summary,
                status: super::ui::chat::ToolStatus::Running,
                output: None,
                pinned: None,
            },
        }
    }

    /// Flush any buffered streaming reasoning chunks into the chat stream so
    /// reasoning text is never lost across ticks or phase transitions.
    pub fn flush_pending_reasoning(&mut self) {
        if self.pending_reasoning.is_empty() {
            return;
        }
        let buffered = std::mem::take(&mut self.pending_reasoning);
        self.chat.push_thinking(&buffered);
        self.reasoning_flushed_at = Some(std::time::Instant::now());
        if let Some(start) = self.thinking_start {
            self.chat.update_thinking(start.elapsed().as_secs_f64());
        }
    }

    /// Flush any pending streamed reasoning and stamp the finished duration.
    pub fn finish_thinking(&mut self, seconds: f64) {
        self.flush_pending_reasoning();
        self.reasoning_flushed_at = None;
        self.chat.finish_thinking(seconds);
    }

    /// Project any dirty streaming tool-call argument buffers whose throttle
    /// interval has elapsed, keeping progressive display updates capped at
    /// `TOOL_DELTA_PROJECTION_INTERVAL`.
    pub fn flush_pending_tool_deltas(&mut self) {
        let now = std::time::Instant::now();
        let mut updates = Vec::new();
        for (id, pending) in &mut self.pending_tool_calls {
            if pending.started || !pending.dirty || pending.name.is_empty() {
                continue;
            }
            if pending.last_projected_at.is_some_and(|at| {
                now.saturating_duration_since(at) < TOOL_DELTA_PROJECTION_INTERVAL
            }) {
                continue;
            }
            pending.dirty = false;
            pending.last_projected_at = Some(now);
            updates.push((
                id.clone(),
                parse_tool_start_partial(&pending.name, &pending.arguments),
            ));
        }
        if !updates.is_empty() {
            self.flush_pending_reasoning();
            self.chat.collapse_thinking();
            self.chat.end_text();
            self.thinking_start = None;
            for (id, kind) in updates {
                let display = self.tool_start_display(kind);
                self.chat.upsert_tool_display(id, display);
            }
        }
    }

    /// The model response in flight is being sent again: drop what it
    /// streamed, which the replacement does not continue.
    pub fn retract_response(&mut self) {
        self.pending_reasoning.clear();
        self.reasoning_flushed_at = None;
        self.chat.retract_response();
        self.pending_tool_calls.retain(|_, pending| pending.started);
        self.thinking_start = None;
    }

    /// Handle an agent event. Returns true if stream ended.
    pub fn handle_agent_event(&mut self, result: Result<TimedEvent, AgentError>) -> bool {
        match result {
            // A subagent's events ride its parent's stream; its own views
            // show them.
            Ok(TimedEvent { agent, .. }) if !agent.is_main() => false,
            Ok(TimedEvent { event, .. }) => {
                match event {
                    AgentEvent::BlockDelta {
                        kind: OutputKind::Text,
                        text: chunk,
                        ..
                    } => {
                        self.activity_phase = crate::ui::chat::ActivityPhase::Working;
                        self.flush_pending_reasoning();
                        self.chat.collapse_thinking();
                        self.thinking_start = None;
                        self.reasoning_flushed_at = None;
                        self.decode_meter.note_output(chunk.len());
                        self.chat.push_text(&chunk);
                        self.input_visible = true;
                    }
                    AgentEvent::BlockDelta {
                        kind: OutputKind::Reasoning,
                        text: chunk,
                        ..
                    } => {
                        self.activity_phase = crate::ui::chat::ActivityPhase::Thinking;
                        self.decode_meter.note_output(chunk.len());
                        if self.thinking_start.is_none() {
                            self.thinking_start = Some(std::time::Instant::now());
                        }
                        self.pending_reasoning.push_str(&chunk);
                        let flush_due = self
                            .reasoning_flushed_at
                            .is_none_or(|at| at.elapsed() >= REASONING_FLUSH_INTERVAL);
                        if flush_due {
                            self.flush_pending_reasoning();
                        }
                    }
                    AgentEvent::ToolCallDelta {
                        call,
                        name,
                        arguments_fragment,
                        ..
                    } => {
                        let id = call.as_str().to_owned();
                        self.activity_phase = crate::ui::chat::ActivityPhase::Working;
                        self.decode_meter.note_output(arguments_fragment.len());
                        let now = std::time::Instant::now();
                        let kind = {
                            let pending = self.pending_tool_calls.entry(id.clone()).or_default();
                            if !name.is_empty() {
                                pending.name.clone_from(&name);
                            }
                            pending.arguments.push_str(&arguments_fragment);
                            pending.dirty = true;
                            let due = pending.last_projected_at.is_none_or(|at| {
                                now.saturating_duration_since(at) >= TOOL_DELTA_PROJECTION_INTERVAL
                            });
                            if pending.started || pending.name.is_empty() || !due {
                                None
                            } else {
                                pending.dirty = false;
                                pending.last_projected_at = Some(now);
                                Some(parse_tool_start_partial(&pending.name, &pending.arguments))
                            }
                        };
                        if let Some(kind) = kind {
                            // Materialize the call the moment its name is
                            // known and throttle progressive argument updates;
                            // the canonical start re-parses and replaces it.
                            self.flush_pending_reasoning();
                            self.chat.collapse_thinking();
                            self.chat.end_text();
                            self.thinking_start = None;
                            let display = self.tool_start_display(kind);
                            self.chat.upsert_tool_display(id, display);
                        }
                    }
                    AgentEvent::ToolCallStarted {
                        call,
                        name,
                        arguments,
                        origin: ToolOrigin::Hosted,
                        ..
                    } => {
                        // Provider-hosted call (server-side web search etc.):
                        // visible like a tool call, executed by the provider.
                        let detail = arguments
                            .as_str()
                            .map_or_else(|| arguments.to_string(), str::to_owned);
                        self.activity_phase = crate::ui::chat::ActivityPhase::Working;
                        self.flush_pending_reasoning();
                        self.chat.collapse_thinking();
                        self.chat.end_text();
                        self.thinking_start = None;
                        self.decode_meter.note_boundary();
                        let id = call.as_str().to_owned();
                        self.hosted_tool_calls.insert(id.clone(), name.clone());
                        self.chat.push_builtin(id, name, detail);
                    }
                    AgentEvent::ToolCallStarted {
                        call,
                        name,
                        arguments,
                        ..
                    } => {
                        let id = call.as_str().to_owned();
                        let arguments = arguments.to_string();
                        self.activity_phase = crate::ui::chat::ActivityPhase::Working;
                        self.flush_pending_reasoning();
                        self.chat.collapse_thinking();
                        self.chat.end_text();
                        self.thinking_start = None;
                        // Args that never streamed as deltas still count as
                        // decoded output.
                        let streamed = self
                            .pending_tool_calls
                            .get(&id)
                            .map_or(0, |pending| pending.arguments.len());
                        self.decode_meter
                            .note_output(arguments.len().saturating_sub(streamed));
                        self.decode_meter.note_boundary();
                        if let Some(pending) = self.pending_tool_calls.get_mut(&id) {
                            pending.started = true;
                            pending.dirty = false;
                        }
                        self.show_tool_start(id, parse_tool_start(&name, &arguments));
                    }
                    AgentEvent::RequestStarted { .. } => {
                        self.activity_phase = crate::ui::chat::ActivityPhase::Stage(
                            may_client::client::TurnStage::WaitingForModel,
                        );
                    }
                    AgentEvent::ToolCallEnded { call, result, .. } => {
                        let id = call.as_str().to_owned();
                        if let Some(tool) = self.hosted_tool_calls.remove(&id) {
                            // The provider reports the call done; wait on the
                            // next model response (Thinking only starts if
                            // reasoning arrives).
                            self.activity_phase = crate::ui::chat::ActivityPhase::Stage(
                                may_client::client::TurnStage::WaitingForModel,
                            );
                            self.decode_meter.note_boundary();
                            self.chat
                                .finish_builtin(&id, &tool, result.render_for_model());
                        } else {
                            // Back to waiting on the model for the next burst.
                            self.activity_phase = crate::ui::chat::ActivityPhase::Stage(
                                may_client::client::TurnStage::WaitingForModel,
                            );
                            self.show_tool_end(&id, &result);
                            self.live_reads.remove(&id);
                            self.pending_tool_calls.remove(&id);
                            self.request_file_diff(&id);
                            self.spawn_refresh_todos();
                        }
                    }
                    // A reply that ends without tool calls may be followed
                    // by another in the same run (the harness re-prompting,
                    // a background command finishing): it starts a block of
                    // its own instead of being glued onto this one.
                    AgentEvent::TurnEnded { tool_calls, .. } => {
                        self.flush_pending_reasoning();
                        if tool_calls == 0 {
                            self.chat.end_text();
                            self.decode_meter.note_boundary();
                        }
                        self.chat.seal_response();
                    }
                    // A failed run reports as the error it carries.
                    AgentEvent::RunEnded {
                        outcome: RunOutcome::Failed { .. },
                        ..
                    } => {}
                    AgentEvent::RunEnded { .. } => {
                        // Text was already streamed as block deltas; just
                        // finalize the message.
                        self.flush_pending_reasoning();
                        self.chat.collapse_thinking();
                        self.chat.finish_running_calls();
                        self.chat.end_text();
                        self.decode_meter.note_boundary();
                        self.pending_tool_calls.clear();
                        self.input_visible = true;
                        // The turn may have edited tasks.md without a tool
                        // call ending after the edit (or in a foreign turn).
                        self.spawn_refresh_todos();
                        // Signal that processing is complete
                        return true;
                    }
                    AgentEvent::RequestEnded {
                        usage: Some(usage), ..
                    } => {
                        self.decode_meter.note_usage(usage.completion_tokens);
                        self.usage = Some(usage);
                    }
                    AgentEvent::CompactionRecovery {
                        error,
                        alerts_removed,
                        outputs_spilled,
                        ..
                    } => {
                        self.chat
                            .push_compaction_recovery(&error, alerts_removed, outputs_spilled);
                    }
                    // Lifecycle events are used for runtime coordination, not rendered.
                    _ => {}
                }
                false
            }
            Err(e) => {
                tracing::error!("Agent error: {}", e);
                self.decode_meter.note_boundary();
                self.pending_tool_calls.clear();
                self.flush_pending_reasoning();
                // Display error to user
                self.chat.collapse_thinking();
                self.chat.finish_running_calls();
                self.chat.push_error(&format!("{e}"));
                self.input_visible = true;
                true
            }
        }
    }

    /// Called when agent stream ends.
    pub const fn finish_processing(&mut self) {
        self.processing = false;
    }

    /// Get next queued message if any.
    pub fn next_queued(&mut self) -> Option<PendingMessage> {
        if !self.processing && !self.queue.is_empty() {
            self.queue.dequeue()
        } else {
            None
        }
    }

    /// The suggested prompt when it belongs to the attached session and
    /// the input is empty — the only state in which ghost text shows.
    fn own_visible_suggestion(&self) -> Option<&str> {
        visible_suggestion(
            self.prompt_suggestion.as_ref(),
            &self.input,
            self.session_manager
                .current()
                .map(|session| session.id.as_str()),
        )
    }

    /// Mirror the daemon's pending-message queue from the last runtime
    /// snapshot, so an enqueued message keeps a
    /// `[steer]`/`[queue]` preview until the turn it starts renders it.
    pub fn sync_queue_from_runtime(&mut self) {
        let runtime = &self.session_runtime;
        self.queue.replace(
            runtime
                .pending_immediate
                .as_ref()
                .map(PendingMessage::from_wire),
            runtime
                .queued_messages
                .iter()
                .map(PendingMessage::from_wire)
                .collect(),
        );
    }

    /// Get current session ID for display.
    pub fn session_id_display(&self) -> String {
        self.session_manager
            .current()
            .map_or_else(|| "none".to_string(), |s| s.id.to_string())
    }

    /// The session's effective reasoning effort: the rung it selected, the
    /// last rung selected anywhere (`config.last_effort`), or medium before
    /// any selection — "default" is never a provider-decided level.
    pub fn effective_effort(&self) -> &str {
        self.current_effort
            .as_deref()
            .or(self.config.last_effort.as_deref())
            .unwrap_or(may_providers::models::DEFAULT_EFFORT)
    }

    /// The effort rungs one model selector offers: the family's served rungs
    /// when the catalog reports them, else the provider protocol's generic ladder.
    fn effort_ladder_for_selector(
        &self,
        selector: &may_protocol::model_selector::ModelSelector,
    ) -> Vec<&'static str> {
        may_providers::models::effort_ladder(
            &self.family_effort_rungs,
            selector.provider_id(),
            selector.model_id(),
            self.provider_type_for_selector(selector),
        )
    }

    /// The effort rungs `/effort` offers for the current model: the
    /// family's served rungs when the catalog reports them, else the
    /// provider protocol's generic ladder.
    pub fn effort_ladder_for_current(&self) -> Vec<&'static str> {
        let selector = self.current_model.as_deref().and_then(|model| {
            model
                .parse::<may_protocol::model_selector::ModelSelector>()
                .ok()
        });
        selector.map_or_else(
            || may_providers::models::provider_effort_ladder(self.current_provider_type()).to_vec(),
            |selector| self.effort_ladder_for_selector(&selector),
        )
    }

    /// The ladder index of `effort`, falling back to the medium rung when it
    /// is not on this model's ladder.
    pub fn effort_ladder_index_for(&self, effort: &str) -> usize {
        self.effort_ladder
            .iter()
            .position(|rung| *rung == effort)
            .or_else(|| {
                self.effort_ladder
                    .iter()
                    .position(|rung| *rung == may_providers::models::DEFAULT_EFFORT)
            })
            .unwrap_or(0)
    }

    /// The ladder index of [`Self::effective_effort`], falling back to the
    /// medium rung when the effective level is not on this provider's ladder.
    pub fn effort_ladder_index(&self) -> usize {
        self.effort_ladder_index_for(self.effective_effort())
    }

    /// Get model name for display.
    pub fn model_display(&self) -> String {
        // Show the actual model being used - no fallback
        self.current_model.as_ref().map_or_else(
            || "No model".to_string(),
            |model| {
                model
                    .parse::<may_protocol::model_selector::ModelSelector>()
                    .map_or_else(
                        |_| model.clone(),
                        |selector| may_providers::models::model_display_label(selector.model_id()),
                    )
            },
        )
    }

    /// Set the execution mode of a session that has not materialized yet,
    /// mirroring it locally because there is no daemon session to patch.
    /// Returns whether the current session is still ephemeral.
    pub fn set_ephemeral_execution_mode(
        &mut self,
        execution_mode: may_protocol::execution_mode::ExecutionMode,
    ) -> bool {
        let Some(session) = self
            .session_manager
            .current_mut()
            .filter(|session| !session.persisted)
        else {
            return false;
        };
        session.execution_mode = Some(execution_mode.clone());
        self.session_runtime.execution_mode = execution_mode;
        true
    }

    /// Set the current model being used.
    pub fn set_current_model(&mut self, model: &str) {
        // The window belongs to the model: the daemon sends the new one
        // with the next usage.
        if self.current_model.as_deref() != Some(model) {
            self.context_window = None;
        }
        self.current_model = Some(model.to_string());
    }

    /// Get context usage information for display.
    /// Returns (`prompt_tokens`, `context_window`) if available.
    pub fn context_usage(&self) -> Option<(u32, u32)> {
        let usage = self.usage.as_ref()?;
        let prompt_tokens = usage.prompt_tokens?;
        let context_window = self.context_window?;
        Some((prompt_tokens, context_window))
    }
}

/// An unknown tool's argument payload as expanded-body lines: the raw text
/// when it fits on one line, pretty-printed JSON otherwise.
fn pretty_arguments(arguments: &str) -> Vec<String> {
    if arguments.lines().count() <= 1 {
        return arguments.lines().map(str::to_string).collect();
    }
    serde_json::from_str::<serde_json::Value>(arguments).map_or_else(
        |_| arguments.lines().map(str::to_string).collect(),
        |value| {
            serde_json::to_string_pretty(&value).map_or_else(
                |_| arguments.lines().map(str::to_string).collect(),
                |pretty| pretty.lines().map(str::to_string).collect(),
            )
        },
    )
}

/// What confirming `AppMode::EffortSelect` configures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EffortSelectPurpose {
    /// The current session's main agent (`/effort`).
    #[default]
    Session,
    /// The hidden Truman simulator (`/truman effort`).
    Truman,
}

/// Truman state to patch after choosing a simulator model, or `None` when
/// Truman is inactive and only the configured default changes.
#[must_use]
pub fn truman_model_patch_state(
    active: Option<&may_protocol::truman::TrumanModeState>,
    pending_prompt: Option<&str>,
    model: may_protocol::model_selector::ModelSelector,
) -> Option<may_protocol::truman::TrumanModeState> {
    if let Some(prompt) = pending_prompt {
        return Some(may_protocol::truman::TrumanModeState {
            prompt: prompt.to_string(),
            model,
            effort: None,
        });
    }
    active.map(|active| may_protocol::truman::TrumanModeState {
        model,
        ..active.clone()
    })
}

/// What selecting a model in `AppMode::ModelSelect` configures.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ModelSelectPurpose {
    /// Switch the current session's main model (`/model`).
    #[default]
    SessionModel,
    /// Configure `experimental.truman_model` and optionally activate a pending `/truman <prompt>`.
    TrumanModel {
        /// Truman mode premise prompt to activate immediately once the model is chosen.
        pending_prompt: Option<String>,
    },
    /// Choose the companion sidekick model Fusion mode runs on.
    FusionSidekick,
}

/// Actions returned by event handling.
#[derive(Debug)]
pub enum SendAction {
    /// User wants to quit.
    Quit,
    /// The daemon runs a newer build than this process: leave the screen and
    /// start the executable on disk in the same session.
    Relaunch,
    /// User wants the session's running agent stopped, then to quit.
    StopAgentAndQuit,
    /// User wants to create a new session.
    NewSession,
    /// User wants a new session that runs entirely on a cloud machine of
    /// this machine type.
    NewCloudSession(String),
    /// User wants to load an existing session.
    LoadSession(SessionId),
    /// Send this message to the agent.
    Send(PendingMessage),
    /// Persist a pending message for later dispatch.
    EnqueuePending(PendingMessage),
    /// Withdraw an unconsumed pending `steer` message back into the input box.
    WithdrawSteer(PendingMessage),
    /// Ask the daemon for a catch-up recap of the session.
    Recap,
    /// Flip the session's orchestrator execution mode.
    ToggleOrchestrator,
    /// Toggle or configure Fusion execution mode (`/fusion [provider::model|model|off]`).
    ToggleFusion(Option<String>),
    /// Enable experimental Truman mode with `prompt` and `model`.
    EnableTruman {
        /// Truman mode premise prompt.
        prompt: String,
        /// Truman simulator model selector (`provider::model`).
        model: String,
    },
    /// Disable experimental Truman mode on the current session.
    DisableTruman,
    /// Save `experimental.truman_model` and optionally activate a pending `/truman <prompt>`.
    ConfigureTrumanModel {
        /// Selected Truman simulator model selector (`provider::model`).
        model: String,
        /// Pending Truman prompt to activate right after saving the model.
        pending_prompt: Option<String>,
    },
    /// Flip the session's yolo switch.
    ToggleYolo,
    /// Turn memory off for the rest of this session (`/memory off`).
    MemoryOff,
    /// Mark the user asleep for every session; this session's agent says
    /// good night.
    Sleep,
    /// End the user's sleep state (`/sleep off`).
    Wake,
    /// Show an open question of the session in the answer modal.
    OpenQuestions,
    /// Reload the session's history, which turns this client missed
    /// changed.
    ReloadHistory,
    /// Raise a desktop notification through the terminal: a popup of some
    /// session waits on the user.
    DesktopNotification(Box<may_protocol::notification::UserNotification>),
    /// Submit an ask-user response.
    RespondAskUser {
        /// ID of the pending ask-user request being answered.
        request_id: String,
        /// In-process response channel when the turn runs locally, or `None`
        /// for daemon-held prompts and open questions.
        request: Option<may_harness::harness::ask_user::AskUserRequest>,
        /// Whether a run is blocked waiting on this response.
        blocking: bool,
        /// The user's answers, one entry per question.
        answers: Vec<may_protocol::ask_user::QuestionAnswer>,
    },
    /// Start GitHub Copilot OAuth authentication.
    StartCopilotAuth,
    /// Open Copilot auth URL in browser and copy code to clipboard.
    OpenCopilotAuthUrl {
        /// OAuth URL to open in the browser.
        url: String,
        /// Device-flow code to copy to the clipboard.
        code: String,
    },
    /// Start `ChatGPT` subscription OAuth authentication.
    StartChatgptAuth,
    /// Open the `ChatGPT` authorization URL in a browser.
    OpenChatgptAuthUrl {
        /// Authorization URL to open in the browser.
        url: String,
        /// Device-flow user code to copy to the clipboard (empty for browser flow).
        code: String,
    },
    /// Start xAI Grok OAuth authentication.
    StartGrokAuth,
    /// Open the xAI verification URL in a browser and copy the user code.
    OpenGrokAuthUrl {
        /// Verification URL to open in the browser.
        url: String,
        /// Device-flow user code to copy to the clipboard.
        code: String,
    },
    /// Start `OpenRouter` OAuth authentication.
    StartOpenrouterAuth,
    /// Start the local Quotio helper connection flow.
    StartQuotioAuth,
    /// Open the `OpenRouter` authorization URL in a browser.
    OpenOpenrouterAuthUrl {
        /// Authorization URL to open in the browser.
        url: String,
    },
    /// Submit the pasted `OpenRouter` callback URL, code, or `sk-or-` key.
    SubmitOpenrouterCode {
        /// The pasted text to resolve.
        input: String,
    },
    /// Configure `host` for a personal access token login.
    ForgeToken {
        /// The forge host.
        host: String,
        /// The token to store.
        token: String,
    },
    /// Configure `host` for its CLI login (`gh`/`glab`).
    ForgeCli {
        /// The forge host.
        host: String,
    },
    /// Start `host`'s OAuth device flow with `client_id`.
    ForgeOauth {
        /// The forge host.
        host: String,
        /// The OAuth application's `client_id`.
        client_id: String,
    },
    /// Disconnect `host`: drop its credentials and `[forge]` entry.
    ForgeLogout {
        /// The forge host.
        host: String,
    },
    /// Switch to a different model for this session.
    SwitchModel(String),
    /// Set the session's reasoning effort (`None` clears to provider default).
    SetEffort(Option<String>),
    /// Set the active Truman simulator's reasoning effort.
    SetTrumanEffort(String),
    /// Compact the conversation history with optional focus hint.
    Compact(Option<String>),
    /// Write the recent-log snapshot to `~/.may/bugs`.
    BugReport,
    /// Measure and display context-window usage.
    ContextReport,
    /// Aggregate and display provider usage and cost for `/usage`.
    UsageReport,
    /// Dump the verbatim assembled context to the session's outputs dir.
    ContextDump,
    /// MCP server management actions.
    McpAdd {
        /// Name of the MCP server to add.
        name: String,
        /// Command used to launch the server.
        command: String,
        /// Arguments passed to the launch command.
        args: Vec<String>,
    },
    /// Remove an MCP server.
    McpRemove {
        /// Name of the MCP server to remove.
        name: String,
    },
    /// Reconnect an MCP server.
    McpReconnect {
        /// Name of the MCP server to reconnect.
        name: String,
    },
    /// SSH server management actions.
    SshAdd {
        /// Display name for the SSH server.
        name: String,
        /// SSH destination, e.g. `user@host`.
        target: String,
    },
    /// Remove an SSH server.
    SshRemove {
        /// Name of the SSH server to remove.
        name: String,
    },
    /// Toggle an SSH server attachment on the active profile.
    SshToggleAttachment {
        /// Name of the SSH server to attach or detach.
        name: String,
    },
    /// Answer the launch-directory grant prompt.
    RespondLaunchGrant {
        /// The directory being decided.
        dir: std::path::PathBuf,
        /// `workspace.toml` the decision is written to.
        config_path: std::path::PathBuf,
        /// Whether the user granted read/write access to the launch dir.
        approved: bool,
    },
    /// Answer the repo-trust prompt.
    RespondRepoTrust {
        /// The repository's worktree root.
        worktree: std::path::PathBuf,
        /// Whether the remote is GitHub-backed.
        kind: may_config::repo_kind::RepoKind,
        /// `workspace.toml` the decision is written to.
        config_path: std::path::PathBuf,
        /// The picked level; `None` leaves the decision unchanged.
        level: Option<may_protocol::trust::TrustLevel>,
    },
    /// Submit a workspace approval response.
    RespondWorkspace {
        /// ID of the pending workspace request being answered.
        request_id: String,
        /// The in-process request that was presented to the user; `None`
        /// when the daemon holds it.
        request: Option<may_harness::workspace_request::WorkspaceRequest>,
        /// Whether the user approved the request.
        approved: bool,
    },
    /// Submit a permission approval response.
    RespondPermission {
        /// ID of the pending permission request being answered.
        request_id: String,
        /// Whether the user approved the permission request.
        approved: bool,
    },
    /// Skill management actions.
    SkillInstall {
        /// GitHub repository (`owner/name`) to install the skill from.
        repo: String,
    },
    /// Delete an installed skill.
    SkillDelete {
        /// Directory name of the skill to delete.
        dir_name: String,
    },
    /// Import a Codex/Claude agent's global rules and skills: copy the
    /// skills and open the session that rewrites the rules.
    RulesImport(may_client::session::import::ForeignAgent),
    /// Import a Codex/Claude transcript into a new session.
    ResumeImport {
        /// Which agent's transcript to parse.
        source: may_client::session::import::ForeignAgent,
        /// Session id, id prefix, or transcript path.
        query: String,
    },
    /// Rewind the conversation to before the user message at
    /// `history_index`, optionally restoring the code too.
    Rewind {
        /// Position of the target user message in session history.
        history_index: usize,
        /// Whether to restore tracked files to the prompt's checkpoint.
        restore_code: bool,
    },
    /// Run a bash-mode (`!`) command in may's environment.
    RunBash {
        /// Chat element id (`bash-*`) already rendering this run.
        call_id: String,
        /// The raw command to execute.
        command: String,
        /// The secrets the command runs with and its output is masked by.
        secrets: may_config::secrets::Secrets,
    },
    /// Store a secret in the OS keychain and refresh the session env file.
    StoreSecret {
        /// Environment variable name.
        key: String,
        /// Secret value — never persisted to transcript or input history.
        value: String,
    },
}

/// How much of a tool call's output a `/btw` request carries, in characters.
const BTW_OUTPUT_CHARS: usize = 600;

/// A terminal call as the `/btw` request recounts it.
#[derive(askama::Template)]
#[template(path = "btw_terminal_call.txt", escape = "none")]
struct BtwTerminalCall<'a> {
    description: &'a str,
    command: &'a str,
    output_tail: Option<String>,
}

/// A labelled action call as the `/btw` request recounts it.
#[derive(askama::Template)]
#[template(path = "btw_action_call.txt", escape = "none")]
struct BtwActionCall<'a> {
    chip: &'a str,
    summary: &'a str,
    output_tail: Option<String>,
}

/// The leading part of a call's output, none when it printed nothing.
fn btw_output_tail(output: Option<&super::ui::chat::TerminalCallInfo>) -> Option<String> {
    output
        .filter(|info| !info.output.is_empty())
        .map(|info| info.output.chars().take(BTW_OUTPUT_CHARS).collect())
}

fn btw_message(role: &str, content: impl Into<String>) -> may_client::daemon::types::BtwMessage {
    may_client::daemon::types::BtwMessage {
        role: role.to_string(),
        content: content.into(),
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "synchronous OS file manager launch runs inside blocking::unblock"
)]
fn open_sandbox_dir(dir: &std::path::Path) -> Result<(), String> {
    if !dir.exists() {
        return Err(format!(
            "Sandbox directory does not exist: {}",
            dir.display()
        ));
    }
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "linux")]
    let program = "xdg-open";
    #[cfg(target_os = "windows")]
    let program = "explorer";

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        let output = std::process::Command::new(program)
            .arg(dir)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|error| format!("Failed to open sandbox folder: {error}"))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exited with {}", output.status)
        };
        Err(format!("Failed to open sandbox folder: {detail}"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err(format!(
            "Opening folders is not supported on this platform: {}",
            dir.display()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        App, AppEvent, Attachment, ClipboardPasteResult, EffortSelectPurpose, KeyCode,
        KeyModifiers, MayConfig, MessageRole, ModelSelectPurpose, STATUS_TEXT_ALREADY_ATTACHED,
        STATUS_TEXT_ATTACHED, STATUS_TEXT_ATTACHED_REPASTE, SendAction, TextManager, TimedEvent,
        pasted_text, truman_model_patch_state,
    };
    use super::{AppMode, ConfigEditMode, same_click_spot, utf8_complete_len};
    use crate::ui::chat::ChatElement;
    use may_client::session::SessionManager;

    /// An app over a scratch May directory with one attached session,
    /// returning the session id. The directory must outlive the app.
    async fn app_with_session(dir: &std::path::Path) -> (App, String) {
        #[derive(Debug)]
        struct NoopHostModifiers;
        impl super::HostModifierSource for NoopHostModifiers {
            fn open_modifiers(&self) -> KeyModifiers {
                KeyModifiers::NONE
            }
        }

        let _ = executor_core::try_init_global_executor(executor_core::tokio::TokioGlobal);
        let mut sessions = SessionManager::at(dir.to_path_buf())
            .await
            .expect("session manager");
        let id = sessions
            .create_session_in_profile(
                may_protocol::session_summary::SessionId::from_string("amber-river"),
                None,
                None,
            )
            .expect("session")
            .id
            .as_str()
            .to_string();
        let (tx, _rx) = async_channel::unbounded();
        // A send needs a configured provider and model — tests exercise
        // the send path, so the fixture carries one.
        let mut config = MayConfig::default();
        config.provider.insert(
            "anthropic".to_string(),
            may_config::config::ProviderInstance {
                api_key: Some("test-key".to_string()),
                ..may_config::config::ProviderInstance::default()
            },
        );
        config
            .models
            .advanced
            .push(may_protocol::model_selector::TierModel::from_selector(
                may_protocol::model_selector::ModelSelector::new("anthropic", "claude-test"),
            ));
        let secrets = may_config::secrets::Secrets::load(
            &may_config::secrets::SecretStore::new(sessions.may_dir()),
            &config,
        );
        let mut app = App::with_parts(config, sessions, tx, None, None, secrets);
        app.host_modifiers = std::sync::Arc::new(NoopHostModifiers);
        (app, id)
    }

    fn suggest(app: &mut App, session_id: &str, text: &str) {
        app.handle_event(AppEvent::PromptSuggestion {
            request_id: 1,
            session_id: session_id.to_string(),
            text: Some(text.to_string()),
        })
        .expect("suggestion event");
    }

    fn summary(
        id: &str,
        archived: bool,
        working: bool,
    ) -> may_protocol::session_summary::SessionSummary {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "title": format!("title of {id}"),
            "pinned": false,
            "archived": archived,
            "message_count": 1,
            "content_preview": "",
            "working": working,
        }))
        .expect("summary")
    }

    fn session_screen(app: &mut App) -> Vec<String> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).expect("terminal");
        let frame = terminal
            .draw(|frame| crate::ui::render(frame, app))
            .expect("draw");
        crate::ui::test_screen::buffer_screen(frame.buffer)
    }

    /// A `terminal` call whose arguments miss `script` shows as that call
    /// with the invalid-arguments marker and the parse error, as a failed
    /// call, and nothing panics.
    #[tokio::test]
    async fn a_terminal_call_with_malformed_arguments_renders_with_its_error() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        for tool in ["terminal", "terminal_input", "terminal_read"] {
            let kind = crate::agent_event_adapter::parse_tool_start(tool, r#"{"command":"ls"}"#);
            app.show_tool_start(format!("call-{tool}"), kind);
            let display = app.chat.get_tool(&format!("call-{tool}")).expect("shown");
            let super::ToolDisplay::Action {
                chip,
                summary,
                detail,
                status,
                ..
            } = display
            else {
                panic!("malformed call renders as an action");
            };
            assert_eq!(chip, tool);
            assert_eq!(summary, "invalid arguments");
            assert!(detail[0].starts_with("invalid arguments: "), "{detail:?}");
            assert!(
                matches!(status, crate::ui::chat::ToolStatus::Failed(error) if error.contains("missing field")),
                "{status:?}"
            );
        }
        let screen = session_screen(&mut app).join("\n");
        assert!(screen.contains("invalid arguments"), "{screen}");
    }

    /// A pasted image that cannot be saved shows an error in the chat, is not
    /// attached, and leaves the app running.
    #[tokio::test]
    async fn a_paste_that_fails_to_save_shows_an_error_and_keeps_running() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        // A session directory that is a file: the images directory cannot be created.
        let not_a_directory = dir.path().join("not-a-directory");
        std::fs::write(&not_a_directory, b"file").expect("file");
        app.image_manager = Some(super::ImageManager::new(&not_a_directory));

        let image = crate::clipboard::ClipboardImage {
            data: vec![1, 2, 3],
            format: crate::clipboard::ImageFormat::Png,
        };
        app.enqueue_clipboard_result(Ok(crate::clipboard::ClipboardPasteResult::image(image)));
        let paste = app.dequeue_pending_paste().expect("queued paste");
        app.handle_pending_paste(paste).await;

        assert!(app.attachments.is_empty());
        assert!(!app.quit_pending);
        assert!(
            app.chat.elements().iter().any(|element| matches!(
                element,
                ChatElement::Error { message } if message.starts_with("Paste failed: ")
            )),
            "{:?}",
            app.chat.elements()
        );
    }

    /// The Preferences tab lists the jobserver pool size (automatic until
    /// set), Enter opens it for editing, and text that is not a positive
    /// number leaves the edit open without changing the setting.
    #[tokio::test]
    async fn preferences_list_and_edit_the_job_pool_size() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.mode = crate::AppMode::Config;
        app.config_state.section = crate::state::ConfigSection::Preferences;
        app.config_state.selected = 3;

        let auto = format!("auto ({})", may_config::jobserver::default_pool_size());
        let screen = session_screen(&mut app).join("\n");
        assert!(screen.contains("Job pool size"), "{screen}");
        assert!(screen.contains(&auto), "{screen}");

        app.config.sandbox.job_pool_size = std::num::NonZeroUsize::new(6);
        let screen = session_screen(&mut app).join("\n");
        assert!(!screen.contains("auto ("), "{screen}");
        assert!(
            screen
                .lines()
                .any(|line| line.contains("Job pool size") && line.contains('6')),
            "{screen}"
        );

        app.handle_key(KeyCode::Enter, KeyModifiers::NONE)
            .expect("enter");
        assert_eq!(
            app.config_state.edit_text().map(|(text, _)| text),
            Some("6")
        );

        app.handle_key(KeyCode::Backspace, KeyModifiers::NONE)
            .expect("backspace");
        app.handle_key(KeyCode::Char('0'), KeyModifiers::NONE)
            .expect("zero");
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE)
            .expect("save");
        assert!(app.config_state.is_editing(), "zero is refused");
        assert_eq!(
            app.config.sandbox.job_pool_size,
            std::num::NonZeroUsize::new(6)
        );
    }

    const BLOCK_BG: ratatui::style::Color = ratatui::style::Color::Rgb(40, 40, 48);
    const BOX_DRAWING: [char; 8] = ['┌', '┐', '└', '┘', '─', '│', '╭', '╯'];

    /// Draws `app` at `width`×`height`, returning the buffer.
    fn draw_buffer(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                .expect("terminal");
        terminal
            .draw(|frame| crate::ui::render(frame, app))
            .expect("draw")
            .buffer
            .clone()
    }

    fn row_of(buffer: &ratatui::buffer::Buffer, y: u16) -> String {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    }

    /// The jobs panel and the command list are filled blocks: the title is
    /// the block's first row, no box-drawing character appears, and every
    /// cell of the block carries the block colour.
    #[tokio::test]
    async fn popups_are_filled_blocks_without_borders() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.band_bg = Some(BLOCK_BG);

        app.mode = crate::AppMode::Jobs;
        let buffer = draw_buffer(&mut app, 100, 30);
        let title = (0..30)
            .find(|&y| row_of(&buffer, y).contains("Jobs & subagents"))
            .expect("the panel title row");
        let panel_rows = title..title + 6;
        let pad = crate::ui::band::H_PADDING;
        for y in panel_rows {
            let row = row_of(&buffer, y);
            assert!(!row.contains(BOX_DRAWING), "row {y}: {row:?}");
            assert!(
                (pad..100 - pad).all(|x| buffer[(x, y)].bg == BLOCK_BG),
                "row {y} is filled: {row:?}"
            );
        }
        assert!(
            row_of(&buffer, title).trim_start().starts_with("Jobs"),
            "the title is inside the block"
        );

        app.mode = crate::AppMode::Chat;
        app.completion.start_slash("");
        let buffer = draw_buffer(&mut app, 100, 30);
        let title = (0..30)
            .find(|&y| row_of(&buffer, y).contains("Commands"))
            .expect("the list title row");
        let help = (title..30)
            .find(|&y| row_of(&buffer, y).contains("/help"))
            .expect("a command row");
        for y in title..=help {
            let row = row_of(&buffer, y);
            assert!(!row.contains(BOX_DRAWING), "row {y}: {row:?}");
        }
        assert!(
            (title..=help)
                .any(|y| (1..99).any(|x| buffer[(x, y)].bg == ratatui::style::Color::Blue)),
            "the selected row is shown by its background"
        );
    }

    /// The sidebar is one block: no divider column, its whole area filled
    /// with the block colour, which the chat beside it does not use.
    #[tokio::test]
    async fn the_sidebar_is_a_filled_block_without_a_divider() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.band_bg = Some(BLOCK_BG);
        let (width, height) = (160u16, 30u16);
        assert!(app.sidebar.visible_at(width));
        let buffer = draw_buffer(&mut app, width, height);
        let sidebar_width = crate::sidebar::SidebarState::width_for(width);
        let left = width - sidebar_width;
        let gap = crate::ui::band::H_PADDING;
        let bottom_pad = crate::ui::band::V_PADDING;
        let pane_height = height - bottom_pad;
        for y in 0..pane_height {
            assert!(
                (left..width).all(|x| buffer[(x, y)].bg == BLOCK_BG),
                "sidebar row {y} is filled"
            );
            assert!(
                (left..width).all(|x| !BOX_DRAWING
                    .contains(&buffer[(x, y)].symbol().chars().next().unwrap_or(' '))),
                "no divider on row {y}: {:?}",
                row_of(&buffer, y)
            );
        }
        // Inner padding: the first column of the block stays empty.
        assert!((0..pane_height).all(|y| buffer[(left, y)].symbol() == " "));
        // The outer margins on the left, before the sidebar and across the
        // bottom stay unpainted so the input band and sidebar share the same
        // bottom row.
        for y in 0..height {
            for x in 0..gap {
                assert_ne!(
                    buffer[(x, y)].bg,
                    BLOCK_BG,
                    "left margin column {x} on row {y} stays unpainted"
                );
            }
            for x in (left - gap)..left {
                assert_ne!(
                    buffer[(x, y)].bg,
                    BLOCK_BG,
                    "gap column {x} on row {y} must not fuse with sidebar"
                );
            }
        }
        for y in pane_height..height {
            for x in 0..width {
                assert_ne!(
                    buffer[(x, y)].bg,
                    BLOCK_BG,
                    "bottom margin row {y} col {x} stays unpainted"
                );
            }
        }
        assert_eq!(
            app.sidebar.area.bottom(),
            pane_height,
            "sidebar bottom aligns with the input band"
        );
        assert_eq!(
            buffer[(gap, pane_height - 1)].bg,
            BLOCK_BG,
            "input band starts right after the left margin"
        );
        assert_eq!(
            buffer[(left - gap - 1, pane_height - 1)].bg,
            BLOCK_BG,
            "input band reaches the left side of the sidebar gap"
        );
        assert_eq!(
            buffer[(left, pane_height - 1)].bg,
            BLOCK_BG,
            "sidebar bottom row aligns with input band bottom row"
        );
    }

    /// Without the sidebar, the input band keeps matching outer margins on
    /// the left, right and bottom.
    #[tokio::test]
    async fn input_band_keeps_equal_outer_padding_without_sidebar() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.band_bg = Some(BLOCK_BG);
        let (width, height) = (80u16, 24u16);
        assert!(!app.sidebar.visible_at(width));
        let buffer = draw_buffer(&mut app, width, height);
        let h_pad = crate::ui::band::H_PADDING;
        let v_pad = crate::ui::band::V_PADDING;
        let band_bottom = height - 1 - v_pad;
        for x in 0..h_pad {
            assert_ne!(buffer[(x, band_bottom)].bg, BLOCK_BG);
        }
        for x in (width - h_pad)..width {
            assert_ne!(buffer[(x, band_bottom)].bg, BLOCK_BG);
        }
        for y in (height - v_pad)..height {
            for x in 0..width {
                assert_ne!(buffer[(x, y)].bg, BLOCK_BG);
            }
        }
        assert_eq!(buffer[(h_pad, band_bottom)].bg, BLOCK_BG);
        assert_eq!(buffer[(width - h_pad - 1, band_bottom)].bg, BLOCK_BG);
    }

    fn sidebar_screen(app: &mut App, width: u16, height: u16) -> String {
        let buffer = draw_buffer(app, width, height);
        let left = width - crate::sidebar::SidebarState::width_for(width);
        (0..height)
            .map(|y| {
                // A wide glyph owns the cell after it too.
                let mut row = String::new();
                let mut x = left;
                while x < width {
                    let symbol = buffer[(x, y)].symbol();
                    row.push_str(symbol);
                    x += u16::try_from(unicode_width::UnicodeWidthStr::width(symbol).max(1))
                        .expect("width");
                }
                row
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn doing(app: &mut App, rows: &[String]) {
        let content = format!("## Doing\n{}\n", rows.join("\n"));
        app.sidebar.set_tasks("s", Some(&content));
    }

    /// Content taller than the window scrolls, with a marker for what is off
    /// screen, and every entry is reachable.
    #[tokio::test]
    async fn an_overflowing_sidebar_scrolls_and_says_what_is_off_screen() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let rows: Vec<String> = (0..40).map(|n| format!("- task number {n}")).collect();
        doing(&mut app, &rows);

        let first = sidebar_screen(&mut app, 160, 20);
        assert!(first.contains("task number 0"), "{first}");
        assert!(!first.contains("task number 39"), "{first}");
        assert!(first.contains('↓'), "more below is marked: {first}");
        assert!(!first.contains('↑'), "nothing above yet: {first}");
        assert!(app.sidebar.scrollable());

        app.sidebar.scroll_down(usize::MAX);
        let last = sidebar_screen(&mut app, 160, 20);
        assert!(last.contains("task number 39"), "{last}");
        assert!(!last.contains("task number 0\n"), "{last}");
        assert!(last.contains('↑'), "more above is marked: {last}");
        assert!(!last.contains('↓'), "nothing below at the end: {last}");

        app.sidebar.scroll_up(usize::MAX);
        assert!(sidebar_screen(&mut app, 160, 20).contains("task number 0"));
    }

    /// The wheel over the sidebar scrolls it, not the chat.
    #[tokio::test]
    async fn the_wheel_over_the_sidebar_scrolls_the_sidebar() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let rows: Vec<String> = (0..40).map(|n| format!("- task number {n}")).collect();
        doing(&mut app, &rows);
        let _ = draw_buffer(&mut app, 160, 20);
        let wheel = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollDown,
            column: 150,
            row: 5,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        app.handle_mouse(wheel).expect("mouse");
        assert_eq!(app.sidebar.scroll, 3);
    }

    /// A task row with a detail shows it once clicked; a folded section hides
    /// its rows.
    #[tokio::test]
    async fn clicking_expands_a_task_detail_and_folds_a_section() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        doing(
            &mut app,
            &["- 实现侧边栏滚动\n  详细说明在这里".to_string()],
        );
        let (width, height) = (160u16, 20u16);

        let folded = sidebar_screen(&mut app, width, height);
        assert!(folded.contains("实现侧边栏滚动"), "{folded}");
        assert!(!folded.contains("详细说明在这里"), "{folded}");

        let click = |row| crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
            column: 150,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let row_of_text = |screen: &str, needle: &str| {
            u16::try_from(
                screen
                    .lines()
                    .position(|line| line.contains(needle))
                    .expect("row on screen"),
            )
            .expect("row")
        };
        app.handle_mouse(click(row_of_text(&folded, "实现侧边栏滚动")))
            .expect("mouse");
        let open = sidebar_screen(&mut app, width, height);
        assert!(open.contains("详细说明在这里"), "{open}");

        app.handle_mouse(click(row_of_text(&open, "Doing")))
            .expect("mouse");
        let closed = sidebar_screen(&mut app, width, height);
        assert!(closed.contains("▸ Doing"), "{closed}");
        assert!(!closed.contains("实现侧边栏滚动"), "{closed}");
    }

    /// `… N more` lists the rest; CJK titles keep their width.
    #[tokio::test]
    async fn expand_all_reveals_every_detail_and_keeps_cjk_rows_whole() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let rows: Vec<String> = (0..3)
            .map(|n| format!("- 任务{n}：渲染终端界面とレイアウト한국어\n  第{n}个细节"))
            .collect();
        doing(&mut app, &rows);
        let before = sidebar_screen(&mut app, 160, 30);
        assert!(!before.contains("第1个细节"), "{before}");
        app.handle_key(KeyCode::Char('e'), KeyModifiers::ALT)
            .expect("key");
        let after = sidebar_screen(&mut app, 160, 30);
        for n in 0..3 {
            assert!(after.contains(&format!("第{n}个细节")), "{after}");
        }
        assert!(after.contains("任务0"), "{after}");
    }

    #[tokio::test]
    async fn a_working_session_reads_working_in_the_session_list() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.session_list = vec![summary("busy", false, true), summary("calm", false, false)];
        app.mode = crate::AppMode::SessionSelect;

        let screen = session_screen(&mut app).join("\n");
        let busy = screen
            .lines()
            .find(|line| line.contains("title of busy"))
            .expect("busy session listed");
        assert!(busy.contains("Working..."), "{busy}");
        let calm = screen
            .lines()
            .find(|line| line.contains("title of calm"))
            .expect("calm session listed");
        assert!(!calm.contains("Working..."), "{calm}");
    }

    #[tokio::test]
    async fn the_archive_view_titles_the_popup() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.session_view = crate::state::SessionView::Archive;
        app.session_list = vec![summary("old", true, false)];
        app.mode = crate::AppMode::SessionSelect;

        let screen = session_screen(&mut app).join("\n");
        assert!(screen.contains("Archived sessions"), "{screen}");
        assert!(screen.contains("title of old"), "{screen}");

        app.session_view = crate::state::SessionView::Recent;
        let screen = session_screen(&mut app).join("\n");
        assert!(!screen.contains("Archived sessions"), "{screen}");
    }

    fn press(app: &mut App, code: KeyCode) -> Option<SendAction> {
        app.handle_key(code, KeyModifiers::NONE).expect("key")
    }

    /// Typed `/login quotio` starts its connection flow instead of reaching
    /// the model as chat text.
    #[tokio::test]
    async fn typed_login_quotio_starts_the_connection_flow() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.input = "/login quotio".to_string();
        app.cursor = app.input.len();
        let action = app.prepare_message(super::PendingUserMessageMode::Queue);
        assert!(matches!(action, Some(SendAction::StartQuotioAuth)));
        assert!(matches!(app.auth_return, super::AuthReturn::Chat));
    }

    /// Esc leaves a running Quotio connection flow without writing config.
    #[tokio::test]
    async fn esc_cancels_the_quotio_connection_flow() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.auth_return = super::AuthReturn::Login;
        app.start_quotio_auth();
        assert!(press(&mut app, KeyCode::Esc).is_none());
        assert!(matches!(app.mode, AppMode::Login));
        assert!(app.quotio_auth_status.is_none());
        assert!(!app.config.provider.contains_key("quotio"));
    }

    /// An unknown `/login` argument is a command usage error, not a prompt.
    #[tokio::test]
    async fn typed_login_unknown_provider_is_not_sent_to_the_model() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.input = "/login unknown".to_string();
        app.cursor = app.input.len();
        let action = app.prepare_message(super::PendingUserMessageMode::Queue);
        assert!(action.is_none());
        assert!(app.chat.elements().iter().any(|element| matches!(
            element,
            ChatElement::Error { message } if message == "Usage: /login [quotio]"
        )));
    }

    /// Sending without a configured model must not reach the send path —
    /// the TUI stays alive, keeps the draft and points at `/config`
    /// (#558 regression).
    #[tokio::test]
    async fn a_send_without_a_configured_model_stays_alive() {
        let dir = tempfile::tempdir().expect("dir");
        let mut sessions = SessionManager::at(dir.path().to_path_buf())
            .await
            .expect("session manager");
        sessions
            .create_session_in_profile(
                may_protocol::session_summary::SessionId::from_string("amber-river"),
                None,
                None,
            )
            .expect("session");
        let (tx, _rx) = async_channel::unbounded();
        // Deliberately unconfigured: no provider, no model.
        let secrets = may_config::secrets::Secrets::load(
            &may_config::secrets::SecretStore::new(sessions.may_dir()),
            &MayConfig::default(),
        );
        let mut app = App::with_parts(MayConfig::default(), sessions, tx, None, None, secrets);
        app.input = "hello".to_string();
        app.cursor = app.input.len();

        assert!(
            press(&mut app, KeyCode::Enter).is_none(),
            "an unconfigured send must not produce a SendAction"
        );
        assert_eq!(app.input, "hello", "the draft is kept");
        assert_eq!(
            app.status.as_ref().map(|notice| notice.text.as_str()),
            Some("Configure a model with /config"),
            "the hint tells the user where to fix it"
        );

        // Slash commands still work — `/config` is how the user escapes.
        app.input = "/config".to_string();
        app.cursor = app.input.len();
        assert!(
            press(&mut app, KeyCode::Enter).is_some(),
            "slash commands send without a model"
        );
    }

    /// A withdrawn turn restores its prompt text only to the client that sent
    /// it; the daemon owns and restores one-shot rewind alerts across clients.
    #[tokio::test]
    async fn a_withdrawn_message_restores_its_prompt_only_to_its_sender() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let text = "你好 こんにちは 안녕하세요";
        for c in text.chars() {
            press(&mut app, KeyCode::Char(c));
        }
        let Some(SendAction::Send(sent)) = press(&mut app, KeyCode::Enter) else {
            panic!("Enter sends the message");
        };
        assert_eq!(sent.content, text);

        // Another client's withdrawn turn leaves this client's state alone.
        app.withdraw_turn("someone else's".to_string(), false);
        assert_eq!(app.input, "");

        app.withdraw_turn(text.to_string(), true);
        assert_eq!(app.input, text);

        let Some(SendAction::Send(again)) = press(&mut app, KeyCode::Enter) else {
            panic!("Enter sends the restored message");
        };
        assert_eq!(again.content, text);
    }

    #[tokio::test]
    async fn an_unbound_modified_character_is_not_text() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        for modifier in [
            KeyModifiers::CONTROL,
            KeyModifiers::ALT,
            KeyModifiers::SUPER,
        ] {
            for c in ['a', 'k', 'u'] {
                assert!(
                    app.handle_key(KeyCode::Char(c), modifier)
                        .expect("key")
                        .is_none()
                );
            }
        }
        assert_eq!(app.input, "", "no modified key types its letter");

        app.handle_key(KeyCode::Char('A'), KeyModifiers::SHIFT)
            .expect("key");
        press(&mut app, KeyCode::Char('b'));
        assert_eq!(app.input, "Ab", "plain and shifted characters still type");
    }

    /// An Enter carrying Ctrl or Cmd is a link-open request, not a submit:
    /// with no link under the pointer it does nothing.
    #[tokio::test]
    async fn a_modified_enter_never_sends() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        for c in "draft".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        for modifier in [KeyModifiers::SUPER, KeyModifiers::CONTROL] {
            assert!(
                app.handle_key(KeyCode::Enter, modifier)
                    .expect("key")
                    .is_none()
            );
        }
        assert_eq!(app.input, "draft", "a modified Enter sends nothing");
    }

    #[tokio::test]
    async fn a_replayed_turn_is_timed_from_the_daemons_start_and_matched_by_row_id() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;

        app.set_turn_started_at(jiff::Timestamp::now() - std::time::Duration::from_secs(90));
        let elapsed = app.turn_started_at.expect("set").elapsed().as_secs();
        assert!(
            (90..95).contains(&elapsed),
            "counts from the start: {elapsed}"
        );

        let mut prompt = may_protocol::session_messages::ChatMessage::user("hello");
        prompt.id = Some(7);
        app.session_manager.record_unpersisted(prompt);
        let session = app.session_manager.current().expect("session");
        assert!(session.holds_message(7));
        assert!(!session.holds_message(8));
    }

    #[tokio::test]
    async fn permission_sheet_opens_on_the_persisted_trust_level() {
        use may_client::trust::{RepoKind, TrustLevel};

        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let repo = tempfile::tempdir().expect("repo");
        let status = std::process::Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(repo.path())
            .status()
            .expect("git init");
        assert!(status.success());
        app.cwd = repo.path().to_path_buf();
        let home = may_protocol::session_layout::MayHomePaths::new(dir.path().to_path_buf());
        let config_path = app.session_manager.current_profile_id().map_or_else(
            || home.workspace_config(),
            |id| home.profile_home(id).workspace_config(),
        );
        std::fs::create_dir_all(config_path.parent().expect("parent")).expect("profile dir");
        let kind = RepoKind::Forge {
            repo: may_config::forge::ForgeRepo::parse_binding("github:acme/app")
                .expect("repository"),
        };
        may_client::trust::persist(&config_path, repo.path(), Some(&kind), TrustLevel::Local)
            .expect("persist");

        let (tx, rx) = async_channel::unbounded();
        app.event_tx = tx;
        app.open_permission_gate();
        let event = rx.recv().await.expect("permission gate loaded event");
        app.handle_event(event).expect("handle permission gate");
        let super::AppMode::RepoTrust(state) = &app.mode else {
            panic!("/permission inside a repository opens the repo-trust sheet");
        };
        let cursor = state.ask.question_states[0].cursor;
        assert_eq!(
            may_client::trust::option_level(&state.ask.questions[0].option[cursor]),
            Some(TrustLevel::Local),
            "the sheet highlights the level in force, not the first option"
        );
    }

    fn last_error(app: &App) -> Option<&str> {
        app.chat
            .elements()
            .iter()
            .rev()
            .find_map(|element| match element {
                ChatElement::Error { message } => Some(message.as_str()),
                _ => None,
            })
    }

    fn probed_server(name: &str) -> may_config::config::SshServerConfig {
        may_config::config::SshServerConfig {
            name: name.to_string(),
            target: "me@example.test".to_string(),
            platform: may_config::config::SshPlatformConfig {
                os: "Linux".to_string(),
                arch: "x86_64".to_string(),
            },
        }
    }

    #[tokio::test]
    async fn a_successful_ssh_probe_saves_the_server_and_selects_it() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        app.config.upsert_ssh_server(probed_server("first"));
        app.set_persistent_status("Probing SSH server: second");

        let save = app.ssh_probed("second", Ok(probed_server("second")));

        assert!(save, "a probed server must be saved");
        assert_eq!(app.config.ssh_servers.len(), 2);
        assert_eq!(app.config.ssh_servers[1].name, "second");
        assert_eq!(app.ssh_selected, 1);
        assert_eq!(
            app.status.as_ref().map(|s| s.text.as_str()),
            Some("Added SSH server: second")
        );
        assert_eq!(last_error(&app), None);
    }

    #[tokio::test]
    async fn a_failed_ssh_probe_shows_the_error_and_saves_nothing() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        app.set_persistent_status("Probing SSH server: down");

        let save = app.ssh_probed("down", Err("connection timed out".to_string()));

        assert!(!save);
        assert_eq!(app.config.ssh_servers.len(), 0);
        assert!(app.status.is_none());
        assert_eq!(
            last_error(&app),
            Some("Failed to add SSH server down: connection timed out")
        );
    }

    #[tokio::test]
    async fn ssh_popup_toggles_per_profile_attachment_and_renders_checkboxes() {
        use crossterm::event::KeyCode;

        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        app.config.upsert_ssh_server(probed_server("prod"));
        app.config.upsert_ssh_server(probed_server("staging"));
        app.profiles = vec![
            may_db::profile::profile_from_db_parts(
                may_db::entity::profiles::Model {
                    id: "prof-1".to_string(),
                    slug: Some("default".to_string()),
                    name: "Default".to_string(),
                    icon: None,
                    environment: "local".to_string(),
                    container_id: None,
                    persona: None,
                    location_aware: false,
                    pinned_limit: 10,
                    sort_order: 0,
                    created_at: "2026-03-24T00:00:00Z".to_string(),
                    updated_at: "2026-03-24T00:00:00Z".to_string(),
                },
                None,
                vec!["prod".to_string()],
                may_protocol::cloud::ProfileCloud::default(),
            )
            .expect("profile"),
        ];
        app.current_profile_id = Some("prof-1".to_string());
        app.mode = AppMode::SshManage;
        app.ssh_selected = 1;

        let render_popup = |app: &mut App| -> String {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20)).expect("term");
            terminal
                .draw(|frame| crate::ui::render(frame, app))
                .expect("draw");
            let buf = terminal.backend().buffer();
            (0..20)
                .map(|y| (0..80).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let before = render_popup(&mut app);
        assert!(before.contains("[x] prod"), "{before}");
        assert!(before.contains("[ ] staging"), "{before}");
        assert!(before.contains("[Space] Toggle"), "{before}");

        let action = crate::reducer::manage::handle_ssh_key(&mut app, KeyCode::Char(' '));
        assert!(matches!(
            action,
            Some(SendAction::SshToggleAttachment { ref name }) if name == "staging"
        ));
        let (profile_id, updated, attached) =
            app.toggle_ssh_attachment("staging").expect("toggled");
        assert_eq!(profile_id, "prof-1");
        assert!(attached);
        assert_eq!(updated, vec!["prod".to_string(), "staging".to_string()]);

        let after_attach = render_popup(&mut app);
        assert!(after_attach.contains("[x] prod"), "{after_attach}");
        assert!(after_attach.contains("[x] staging"), "{after_attach}");

        app.prune_ssh_attachment("prod");
        assert_eq!(
            app.current_profile().expect("profile").remote_attachments,
            vec!["staging".to_string()]
        );
    }

    #[tokio::test]
    async fn a_refused_daemon_request_is_a_chat_error_not_a_failure() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        let refused: Result<(), crate::runtime::TuiRuntimeError> =
            Err(may_client::client::DaemonClientError::Status {
                path: "/api/permissions/respond".to_string(),
                status: hyper::StatusCode::BAD_REQUEST,
                message: "permission request not found or already resolved".to_string(),
            }
            .into());
        assert!(app.settle(refused).is_none());
        let shown = last_error(&app).expect("the refusal is shown in the chat");
        assert!(shown.contains("already resolved"), "{shown}");
        // The app still handles input afterwards.
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.input, "a");
    }

    #[tokio::test]
    async fn a_failed_session_operation_is_a_chat_error_not_a_failure() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        let failed: Result<(), may_client::session::SessionError> =
            Err(may_client::session::SessionError::NotFound(
                "history position 3 is not a user message".to_string(),
            ));
        assert!(app.settle(failed).is_none());
        let shown = last_error(&app).expect("the failure is shown in the chat");
        assert!(shown.contains("is not a user message"), "{shown}");
        assert_eq!(
            app.settle(Ok::<_, may_client::session::SessionError>(7)),
            Some(7)
        );
    }

    #[tokio::test]
    async fn a_suggestion_frame_shows_for_the_attached_session_only() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, id) = app_with_session(dir.path()).await;
        suggest(&mut app, "another-session", "not mine");
        assert_eq!(app.own_visible_suggestion(), None);
        suggest(&mut app, &id, "run the tests");
        assert_eq!(app.own_visible_suggestion(), Some("run the tests"));
        app.handle_event(AppEvent::PromptSuggestion {
            request_id: 2,
            session_id: id,
            text: None,
        })
        .expect("clear");
        assert_eq!(
            app.own_visible_suggestion(),
            None,
            "a cleared frame hides it"
        );
    }

    #[tokio::test]
    async fn tab_lifts_the_suggestion_into_the_draft_without_sending() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, id) = app_with_session(dir.path()).await;
        suggest(&mut app, &id, "run the tests");
        let action = press(&mut app, KeyCode::Tab);
        assert!(action.is_none(), "accepting never submits");
        assert_eq!(app.input, "run the tests");
        assert_eq!(app.cursor, app.input.len());
        assert!(app.prompt_suggestion.is_none(), "consumed");
        press(&mut app, KeyCode::Char('!'));
        assert_eq!(app.input, "run the tests!", "the lifted text is editable");
    }

    #[tokio::test]
    async fn esc_dismisses_the_suggestion_and_leaves_the_draft_empty() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, id) = app_with_session(dir.path()).await;
        suggest(&mut app, &id, "run the tests");
        assert!(press(&mut app, KeyCode::Esc).is_none());
        assert!(app.prompt_suggestion.is_none());
        assert_eq!(app.input, "");
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.input, "", "nothing left to accept");
    }

    #[tokio::test]
    async fn typing_hides_the_suggestion() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, id) = app_with_session(dir.path()).await;
        suggest(&mut app, &id, "run the tests");
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.input, "h");
        assert_eq!(app.own_visible_suggestion(), None, "hidden while typing");
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.input, "h", "Tab never overwrites a typed draft");
    }

    #[tokio::test]
    async fn recap_command_asks_the_daemon_and_the_frame_adds_a_card() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, id) = app_with_session(dir.path()).await;
        for c in "/recap".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        let mut action = press(&mut app, KeyCode::Enter);
        if action.is_none() {
            action = press(&mut app, KeyCode::Enter);
        }
        assert!(matches!(action, Some(SendAction::Recap)));

        app.handle_event(AppEvent::Recap {
            session_id: id,
            state: "ready".to_string(),
            summary: Some("Tests pass.".to_string()),
            next_action: Some("Merge it.".to_string()),
        })
        .expect("recap frame");
        assert!(matches!(
            app.chat.elements().last(),
            Some(ChatElement::Recap { summary, next_action })
                if summary == "Tests pass." && next_action.as_deref() == Some("Merge it.")
        ));
    }

    /// A reload shows an edit's diff from the reading the daemon served with
    /// the history; the client does not parse the script again.
    #[tokio::test]
    async fn a_reloaded_edit_shows_the_reading_the_daemon_served() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let script =
            "apply_patch <<'P'\n*** Begin Patch\n*** Add File: b.txt\n+one\n*** End Patch\nP\n";
        let arguments = serde_json::json!({ "description": "add b", "script": script }).to_string();
        let start = may_protocol::session_messages::ToolEventRecord::Start {
            id: "c1".to_string(),
            name: "terminal".to_string(),
            arguments: arguments.clone(),
            reading: None,
        };
        let mut served = may_protocol::session_messages::ChatMessage::user(
            serde_json::to_string(&start).expect("start"),
        );
        served.role = MessageRole::Tool;
        // As the daemon attaches it when it serves the history.
        served.reading = Some(may_protocol::command_reading::CommandReading::of(script));
        app.render_history(&[
            may_protocol::session_messages::ChatMessage::user("hi"),
            served,
        ])
        .await;
        let Some(ChatElement::ToolCall {
            display: crate::ui::chat::ToolDisplay::Terminal { reading, .. },
            ..
        }) = app
            .chat
            .elements()
            .iter()
            .find(|element| matches!(element, ChatElement::ToolCall { .. }))
        else {
            panic!("the stored call is shown");
        };
        assert!(
            reading
                .as_ref()
                .and_then(may_protocol::command_reading::CommandReading::summary)
                .is_some()
        );
    }

    /// A session reloaded from the daemon's transcript keeps the whole-command
    /// reading summary of a past call.
    #[tokio::test]
    async fn a_reloaded_transcript_call_shows_its_step_lines() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let script = "cat src/lib.rs | head -n 5";
        let reading = may_protocol::command_reading::CommandReading::of(script);
        let entries = vec![
            may_client::client::WireTranscriptEntry::User {
                id: "1".into(),
                timestamp: None,
                text: "hi".into(),
                attachments: Vec::new(),
            },
            may_client::client::WireTranscriptEntry::ToolCall {
                id: "2".into(),
                timestamp: None,
                call_id: "c1".into(),
                name: "terminal".into(),
                arguments: serde_json::json!({ "description": "look", "script": script })
                    .to_string(),
                status: "running".into(),
                result: None,
                reading: Some(reading.clone()),
                card: None,
            },
        ];
        let messages = may_client::session::chat_messages_from_transcript(&entries);
        app.render_history(&messages).await;
        let Some(ChatElement::ToolCall {
            display: crate::ui::chat::ToolDisplay::Terminal { reading: shown, .. },
            ..
        }) = app
            .chat
            .elements()
            .iter()
            .find(|element| matches!(element, ChatElement::ToolCall { .. }))
        else {
            panic!("the stored call is shown");
        };
        assert_eq!(shown.as_ref(), Some(&reading));
        assert!(reading.summary().is_some());
    }

    /// Rows of one finished turn: a prompt, a completed call and a reply,
    /// ended by `record`.
    fn finished_turn_rows(
        record: &may_protocol::session_messages::TurnEndRecord,
    ) -> Vec<may_protocol::session_messages::ChatMessage> {
        use may_protocol::session_messages::{ChatMessage, ToolEventRecord};
        let tool_row = |event: ToolEventRecord, call: &str| {
            let mut row = ChatMessage::user(serde_json::to_string(&event).expect("tool row"));
            row.role = MessageRole::Tool;
            row.tool_call_id = Some(call.to_string());
            row
        };
        let mut rows = vec![ChatMessage::user("hi")];
        // Two calls: a lone item never folds behind a row of its own.
        for call in ["c1", "c2"] {
            rows.push(tool_row(
                ToolEventRecord::Start {
                    id: call.to_string(),
                    name: "terminal".to_string(),
                    arguments: serde_json::json!({ "description": "look", "script": "ls" })
                        .to_string(),
                    reading: None,
                },
                call,
            ));
            rows.push(tool_row(
                ToolEventRecord::End {
                    id: call.to_string(),
                    name: "terminal".to_string(),
                    result: aither_core::llm::ToolResult::text("done"),
                    refused: false,
                },
                call,
            ));
        }
        rows.push(ChatMessage::assistant("all done", jiff::Timestamp::now()));
        rows.push(ChatMessage::turn_end(record, jiff::Timestamp::now()));
        rows
    }

    /// An interrupted turn keeps its steps expanded behind a reload, the
    /// interrupt notice where the live stop put it.
    #[tokio::test]
    async fn a_reloaded_interrupted_turn_keeps_its_work_expanded() {
        use may_protocol::session_messages::{TurnEndKind, TurnEndRecord};
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let rows = finished_turn_rows(&TurnEndRecord::new(TurnEndKind::Interrupted));
        app.render_history(&rows).await;
        assert!(
            !app.chat
                .elements()
                .iter()
                .any(|element| matches!(element, ChatElement::WorkedFor { .. })),
            "an interrupted turn never folds: {:?}",
            app.chat.elements()
        );
        assert!(
            app.chat
                .elements()
                .iter()
                .any(|element| matches!(element, ChatElement::ToolCall { .. })),
            "its steps stay visible"
        );
        assert!(
            app.chat
                .elements()
                .iter()
                .any(|element| matches!(element, ChatElement::Notice { message }
                    if message == "Interrupted — the turn stopped before finishing.")),
            "the interrupt notice is rebuilt: {:?}",
            app.chat.elements()
        );
    }

    /// A turn the daemon ended keeps its steps expanded with its own
    /// notice; it did not finish either.
    #[tokio::test]
    async fn a_reloaded_daemon_exit_turn_keeps_its_work_expanded() {
        use may_protocol::session_messages::{TurnEndKind, TurnEndRecord};
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let rows = finished_turn_rows(&TurnEndRecord::new(TurnEndKind::DaemonExit));
        app.render_history(&rows).await;
        assert!(
            !app.chat
                .elements()
                .iter()
                .any(|element| matches!(element, ChatElement::WorkedFor { .. })),
            "a daemon-cut turn never folds"
        );
        assert!(
            app.chat
                .elements()
                .iter()
                .any(|element| matches!(element, ChatElement::Notice { message }
                    if message == "The daemon stopped before this turn finished.")),
            "the daemon notice is rebuilt: {:?}",
            app.chat.elements()
        );
    }

    /// A completed turn folds behind its "Worked for" row, exactly as a
    /// turn without an end row does.
    #[tokio::test]
    async fn a_reloaded_completed_turn_folds() {
        use may_protocol::session_messages::{TurnEndKind, TurnEndRecord};
        let dir = tempfile::tempdir().expect("dir");
        for rows in [
            finished_turn_rows(&TurnEndRecord::new(TurnEndKind::Completed)),
            finished_turn_rows(&TurnEndRecord::new(TurnEndKind::Paused)),
        ] {
            let (mut app, _id) = app_with_session(dir.path()).await;
            app.render_history(&rows).await;
            assert!(
                app.chat
                    .elements()
                    .iter()
                    .any(|element| matches!(element, ChatElement::WorkedFor { .. })),
                "the turn folds: {:?}",
                app.chat.elements()
            );
            assert!(
                !app.chat
                    .elements()
                    .iter()
                    .any(|element| matches!(element, ChatElement::Notice { .. })),
                "no notice pretends a stop"
            );
        }
    }

    /// A failed turn folds its work but the error it ended with stays
    /// visible, as the live error does.
    #[tokio::test]
    async fn a_reloaded_failed_turn_folds_and_shows_its_error() {
        use may_protocol::session_messages::TurnEndRecord;
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let rows = finished_turn_rows(&TurnEndRecord::failed("rate limit reached"));
        app.render_history(&rows).await;
        assert!(
            app.chat
                .elements()
                .iter()
                .any(|element| matches!(element, ChatElement::WorkedFor { .. })),
            "the failed turn folds"
        );
        assert!(
            app.chat
                .elements()
                .iter()
                .any(|element| matches!(element, ChatElement::Error { message }
                    if message == "rate limit reached")),
            "the error it ended with is rebuilt: {:?}",
            app.chat.elements()
        );
    }

    #[tokio::test]
    async fn the_status_window_is_the_one_the_daemon_sent() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, id) = app_with_session(dir.path()).await;
        app.usage = Some(aither_core::llm::Usage {
            prompt_tokens: Some(1_000),
            ..aither_core::llm::Usage::default()
        });
        // A model the table lacks: the client looks nothing up.
        app.set_current_model("relay::relay-only-model");
        assert_eq!(
            app.context_usage(),
            None,
            "no window before the daemon sends one"
        );

        app.handle_event(AppEvent::ContextWindow {
            session_id: "another-session".to_string(),
            window: 1,
        })
        .expect("window frame");
        assert_eq!(
            app.context_usage(),
            None,
            "another session's window is ignored"
        );

        app.handle_event(AppEvent::ContextWindow {
            session_id: id,
            window: 262_144,
        })
        .expect("window frame");
        assert_eq!(app.context_usage(), Some((1_000, 262_144)));

        app.set_current_model("relay::another-model");
        assert_eq!(
            app.context_usage(),
            None,
            "a new model drops the old window"
        );
    }

    #[tokio::test]
    async fn the_context_meter_follows_a_compaction_and_returns_to_the_usage() {
        use crate::state::{COMPACTED_HOLD, CompactionMeter};
        use may_client::client::CompactionPhase;
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, id) = app_with_session(dir.path()).await;
        let frame = |session_id: &str, phase| AppEvent::Compaction {
            session_id: session_id.to_string(),
            phase,
        };
        assert_eq!(app.compaction, CompactionMeter::Idle);

        app.handle_event(frame("another-session", CompactionPhase::Started))
            .expect("frame");
        assert_eq!(app.compaction, CompactionMeter::Idle, "another session");

        app.handle_event(frame(&id, CompactionPhase::Started))
            .expect("frame");
        assert_eq!(app.compaction, CompactionMeter::Compacting);

        app.handle_event(frame(&id, CompactionPhase::Applied))
            .expect("frame");
        let CompactionMeter::Compacted { until } = app.compaction else {
            panic!(
                "a finished compaction reads Compacted: {:?}",
                app.compaction
            );
        };

        let start = until.checked_sub(COMPACTED_HOLD).expect("hold start");
        app.compaction
            .clear_expired(start + COMPACTED_HOLD.mul_f32(0.5));
        assert!(app.compaction.is_holding(), "held for the whole hold");
        app.compaction.clear_expired(until);
        assert_eq!(app.compaction, CompactionMeter::Idle);

        // A compaction that changed nothing restores the usage figure.
        for ended in [
            CompactionPhase::NothingToCompact,
            CompactionPhase::Failed,
            CompactionPhase::Discarded,
        ] {
            app.handle_event(frame(&id, CompactionPhase::Started))
                .expect("frame");
            assert_eq!(app.compaction, CompactionMeter::Compacting);
            app.handle_event(frame(&id, ended)).expect("frame");
            assert_eq!(app.compaction, CompactionMeter::Idle, "{ended:?}");
        }
    }

    #[tokio::test]
    async fn usage_events_keep_the_latest_request_not_their_sum() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let usage = |prompt_tokens| {
            let usage = aither_core::llm::Usage {
                prompt_tokens: Some(prompt_tokens),
                ..aither_core::llm::Usage::default()
            };
            Ok(serde_json::from_value::<TimedEvent>(serde_json::json!({
                "at": "2026-11-07T00:00:00Z",
                "agent": [],
                "event": {"RequestEnded": {
                    "request": 1,
                    "usage": serde_json::to_value(usage).expect("usage"),
                    "outcome": "Completed",
                }},
            }))
            .expect("a timed event"))
        };
        app.handle_agent_event(usage(40_000));
        app.handle_agent_event(usage(45_000));
        assert_eq!(
            app.usage.and_then(|u| u.prompt_tokens),
            Some(45_000),
            "each request resends the whole context, so prompt_tokens is \
             the latest request's footprint, not a running total"
        );
    }

    #[tokio::test]
    async fn a_stored_recap_row_is_restored_as_a_card_when_history_reloads() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let record = may_protocol::recap::RecapRecord {
            summary: "Where it stands.".to_string(),
            next_action: None,
            turns: 1,
        };
        let mut row = may_protocol::session_messages::ChatMessage::user("");
        row.role = MessageRole::Recap;
        row.content = serde_json::to_string(&record).expect("record");
        app.render_history(&[may_protocol::session_messages::ChatMessage::user("hi"), row])
            .await;
        assert!(matches!(
            app.chat.elements().last(),
            Some(ChatElement::Recap { summary, next_action: None }) if summary == "Where it stands."
        ));
    }

    #[tokio::test]
    async fn rebuilt_history_never_stacks_worked_for_rows() {
        use may_protocol::session_messages::ChatMessage;
        use may_protocol::session_messages::ToolEventRecord;

        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let at = |second: i64| jiff::Timestamp::from_second(1_800_000_000 + second).expect("time");
        let call = |id: &str, script: &str, second: i64| {
            let start = ToolEventRecord::Start {
                id: id.to_string(),
                name: "terminal".to_string(),
                arguments: serde_json::json!({ "description": script, "script": script })
                    .to_string(),
                reading: None,
            };
            let end = ToolEventRecord::End {
                id: id.to_string(),
                name: "terminal".to_string(),
                result: aither_core::llm::ToolResult::text("done"),
                refused: false,
            };
            [
                ChatMessage::tool(
                    id,
                    serde_json::to_string(&start).expect("start"),
                    at(second),
                ),
                ChatMessage::tool(
                    id,
                    serde_json::to_string(&end).expect("end"),
                    at(second + 1),
                ),
            ]
        };
        // An interrupted turn with no reply, then a normal turn.
        let rows: Vec<ChatMessage> = std::iter::once(ChatMessage::user("実行 运行 실행"))
            .chain(call("terminal:0#a", "one", 2))
            .chain(call("terminal:0#b", "two", 4))
            .chain([ChatMessage::user("next")])
            .chain(call("terminal:0#c", "three", 32))
            .chain(call("terminal:0#d", "four", 40))
            .chain([ChatMessage::assistant("done 完成 완료", at(50))])
            .collect();
        app.render_history(&rows).await;

        let mut previous_row = false;
        let mut rows_seen = 0;
        for element in app.chat.elements() {
            let is_row = matches!(element, ChatElement::WorkedFor { .. });
            assert!(!(is_row && previous_row), "adjacent rows");
            previous_row = is_row;
            rows_seen += usize::from(is_row);
        }
        assert_eq!(rows_seen, 2);
        assert!(matches!(
            app.chat.elements().last(),
            Some(ChatElement::AssistantText { .. })
        ));
    }

    #[tokio::test]
    async fn a_session_loaded_from_the_database_shows_its_tool_calls_folded_per_turn() {
        use crate::ui::chat::ToolDisplay;
        use may_protocol::session_messages::ChatMessage;
        use may_protocol::session_messages::ToolEventRecord;

        let dir = tempfile::tempdir().expect("dir");
        let db = may_db::ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("open database");
        db.create_session("s", None, None)
            .await
            .expect("create session");
        let at = |second: i64| jiff::Timestamp::from_second(1_800_000_000 + second).expect("time");
        let call = |id: &str, script: &str, second: i64| {
            let start = ToolEventRecord::Start {
                id: id.to_string(),
                name: "terminal".to_string(),
                arguments: serde_json::json!({ "description": script, "script": script })
                    .to_string(),
                reading: None,
            };
            let end = ToolEventRecord::End {
                id: id.to_string(),
                name: "terminal".to_string(),
                result: aither_core::llm::ToolResult::text("done"),
                refused: false,
            };
            [
                ChatMessage::tool(
                    id,
                    serde_json::to_string(&start).expect("start"),
                    at(second),
                ),
                ChatMessage::tool(
                    id,
                    serde_json::to_string(&end).expect("end"),
                    at(second + 1),
                ),
            ]
        };
        let mut first = ChatMessage::user("list issues");
        first.timestamp = Some(at(0));
        let mut second = ChatMessage::user("and the backend?");
        second.timestamp = Some(at(30));
        let rows: Vec<ChatMessage> = std::iter::once(first)
            .chain(call("terminal:0#a", "issue list", 2))
            .chain(call("terminal:0#b", "issue list --state all", 4))
            .chain([ChatMessage::assistant("None open.", at(20)), second])
            .chain(call("terminal:0#c", "cat workspace.toml", 32))
            .chain([ChatMessage::assistant("It is local.", at(40))])
            .collect();
        for row in &rows {
            db.append_chat_message("s", row).await.expect("append row");
        }
        let history = may_client::session::load_history_from_db(&db, "s")
            .await
            .expect("load history");

        let (mut app, _id) = app_with_session(dir.path()).await;
        app.render_history(history.messages()).await;

        let commands = |elements: &[ChatElement]| -> Vec<String> {
            elements
                .iter()
                .map(|element| match element {
                    ChatElement::ToolCall {
                        display:
                            ToolDisplay::Terminal {
                                command, status, ..
                            },
                        ..
                    } => {
                        assert!(
                            matches!(status, crate::ui::chat::ToolStatus::Done),
                            "{status:?}"
                        );
                        command.clone()
                    }
                    other => panic!("unexpected folded element {other:?}"),
                })
                .collect()
        };
        let all = app.chat.elements();
        assert!(matches!(&all[0], ChatElement::Welcome { .. }));
        let elements = &all[1..];
        assert_eq!(elements.len(), 6, "{elements:#?}");
        assert!(matches!(&elements[0], ChatElement::UserMessage { .. }));
        let ChatElement::WorkedFor {
            seconds,
            elements: work,
            ..
        } = &elements[1]
        else {
            panic!("first turn is not folded: {:?}", elements[1]);
        };
        assert_eq!(*seconds, 20);
        assert_eq!(commands(work), ["issue list", "issue list --state all"]);
        assert!(
            matches!(&elements[2], ChatElement::AssistantText { content, .. } if content == "None open.")
        );
        assert!(matches!(&elements[3], ChatElement::UserMessage { .. }));
        // A turn whose work is one command shows that command's own row.
        assert_eq!(
            commands(&elements[4..5]),
            ["cat workspace.toml"],
            "{:?}",
            elements[4]
        );
        assert!(
            matches!(&elements[5], ChatElement::AssistantText { content, .. } if content == "It is local.")
        );
    }

    #[test]
    fn utf8_complete_len_holds_only_incomplete_trailing_sequence() {
        assert_eq!(utf8_complete_len(b"hello"), 5);
        assert_eq!(utf8_complete_len(b""), 0);

        // é (2-byte) split mid-sequence — the second byte is held back.
        let split = "é".as_bytes();
        let buf = [b"hi", &split[..1]].concat();
        assert_eq!(utf8_complete_len(&buf), 2);
        let buf = [b"hi", split].concat();
        assert_eq!(utf8_complete_len(&buf), 4);

        // 4-byte emoji split at 1, 2 and 3 bytes — all held.
        let emoji = "🦀".as_bytes();
        for cut in 1..emoji.len() {
            let buf = [b"x", &emoji[..cut]].concat();
            assert_eq!(utf8_complete_len(&buf), 1, "cut {cut}");
        }
        let buf = [b"x", emoji].concat();
        assert_eq!(utf8_complete_len(&buf), 5);

        // A genuinely invalid byte mid-buffer is skipped, not held; only a
        // trailing incomplete sequence shortens the prefix.
        let buf = [b"ok".as_slice(), &[0xff], b"!", &emoji[..2]].concat();
        assert_eq!(utf8_complete_len(&buf), 4);
    }

    fn waiting_permission_snapshot(id: Option<&str>) -> AppEvent {
        let runtime = may_client::client::SessionRuntimeSnapshot {
            waiting_permission: id.map(|id| may_client::client::PermissionPollItem {
                id: id.to_string(),
                request: may_protocol::session_runtime::PersistedPermissionRequestPayload::new(
                    may_protocol::permission::PermissionRequestMode::Unsafe,
                    "rm -rf build".to_string(),
                    None,
                    None,
                ),
            }),
            ..Default::default()
        };
        AppEvent::SessionRuntime(Box::new(may_client::client::SessionRuntimeEvent {
            session_id: "s".to_string(),
            runtime,
        }))
    }

    #[tokio::test]
    async fn an_answered_permission_request_does_not_reopen_the_dialog() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        app.handle_event(waiting_permission_snapshot(Some("p1")))
            .expect("snapshot");
        app.open_waiting_permission();
        assert!(matches!(app.mode, crate::AppMode::PermissionConfirm(_)));
        let action = press(&mut app, KeyCode::Enter);
        assert!(matches!(
            action,
            Some(SendAction::RespondPermission { approved: true, .. })
        ));
        assert!(matches!(app.mode, crate::AppMode::Chat));
        // The daemon has not reported the resolution yet: same snapshot.
        app.open_waiting_permission();
        assert!(
            matches!(app.mode, crate::AppMode::Chat),
            "the stale snapshot must not reopen the answered request"
        );
    }

    /// Every global shortcut that replaces the screen or the session.
    fn mode_shortcuts() -> [KeyCode; 3] {
        [KeyCode::Left, KeyCode::Char('n'), KeyCode::Char('p')]
    }

    /// Ctrl+Left, Ctrl+N and Ctrl+P leave an open permission dialog in
    /// place, and the request is then answered.
    #[tokio::test]
    async fn global_shortcuts_keep_a_pending_permission_dialog() {
        for shortcut in mode_shortcuts() {
            let dir = tempfile::tempdir().expect("dir");
            let (mut app, _) = app_with_session(dir.path()).await;
            app.handle_event(waiting_permission_snapshot(Some("p1")))
                .expect("snapshot");
            app.open_waiting_permission();
            let action = app
                .handle_key(shortcut, KeyModifiers::CONTROL)
                .expect("key");
            assert!(action.is_none(), "{shortcut:?} emits no action");
            assert!(
                matches!(app.mode, crate::AppMode::PermissionConfirm(_)),
                "{shortcut:?} dropped the permission dialog"
            );
            let answer = press(&mut app, KeyCode::Enter);
            assert!(
                matches!(
                    answer,
                    Some(SendAction::RespondPermission { ref request_id, approved: true })
                        if request_id == "p1"
                ),
                "{shortcut:?}: the request is answered"
            );
        }
    }

    /// The same for a workspace approval.
    #[tokio::test]
    async fn global_shortcuts_keep_a_pending_workspace_dialog() {
        for shortcut in mode_shortcuts() {
            let dir = tempfile::tempdir().expect("dir");
            let (mut app, _) = app_with_session(dir.path()).await;
            app.mode = crate::AppMode::WorkspaceConfirm(crate::state::WorkspaceConfirmState {
                request_id: "w1".to_string(),
                path: "/tmp/elsewhere".to_string(),
                reason: "build".to_string(),
                request: None,
            });
            let action = app
                .handle_key(shortcut, KeyModifiers::CONTROL)
                .expect("key");
            assert!(action.is_none(), "{shortcut:?} emits no action");
            assert!(
                matches!(app.mode, crate::AppMode::WorkspaceConfirm(_)),
                "{shortcut:?} dropped the workspace dialog"
            );
            let answer = press(&mut app, KeyCode::Esc);
            assert!(
                matches!(
                    answer,
                    Some(SendAction::RespondWorkspace { ref request_id, approved: false, .. })
                        if request_id == "w1"
                ),
                "{shortcut:?}: the request is answered"
            );
        }
    }

    /// The same for a question a run blocks on, shown from the runtime
    /// snapshot.
    #[tokio::test]
    async fn global_shortcuts_keep_a_blocking_question_dialog() {
        for shortcut in mode_shortcuts() {
            let dir = tempfile::tempdir().expect("dir");
            let (mut app, _) = app_with_session(dir.path()).await;
            let request = may_protocol::session_runtime::PersistedAskUserRequest {
                id: "q1".to_string(),
                questions: vec![may_protocol::session_runtime::PersistedAskUserQuestion {
                    section: String::new(),
                    question: "Which database?".to_string(),
                    option: vec!["PostgreSQL".to_string(), "SQLite".to_string()],
                    multi_select: false,
                    secret: None,
                }],
            };
            app.session_runtime.waiting_ask_user = Some(request.clone());
            app.show_blocking_prompt(crate::AppMode::AskUser(
                crate::AskUserState::for_blocking_prompt(request),
            ));
            assert!(!app.reconcile_open_questions());
            assert!(
                matches!(app.mode, crate::AppMode::AskUser(_)),
                "empty open_questions must not close a daemon-held blocking prompt"
            );
            let action = app
                .handle_key(shortcut, KeyModifiers::CONTROL)
                .expect("key");
            assert!(action.is_none(), "{shortcut:?} emits no action");
            assert!(
                matches!(app.mode, crate::AppMode::AskUser(_)),
                "{shortcut:?} dropped the question"
            );
            let answer = press(&mut app, KeyCode::Enter);
            assert!(
                matches!(
                    answer,
                    Some(SendAction::RespondAskUser { ref request_id, blocking: true, .. })
                        if request_id == "q1"
                ),
                "{shortcut:?}: the question is answered"
            );
        }
    }

    #[tokio::test]
    async fn daemon_blocking_question_survives_empty_open_questions_and_closes_when_resolved() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        let request = may_protocol::session_runtime::PersistedAskUserRequest {
            id: "gate-1".to_string(),
            questions: vec![may_protocol::session_runtime::PersistedAskUserQuestion {
                section: "checkout-state".to_string(),
                question: "How should the session start?".to_string(),
                option: vec!["remote".to_string(), "checkout".to_string()],
                multi_select: false,
                secret: None,
            }],
        };
        app.session_runtime.waiting_ask_user = Some(request.clone());
        app.show_blocking_prompt(crate::AppMode::AskUser(
            crate::AskUserState::for_blocking_prompt(request),
        ));
        assert!(!app.reconcile_open_questions());
        assert!(matches!(app.mode, crate::AppMode::AskUser(_)));
        assert!(app.holds_pending_request());

        app.handle_event(AppEvent::SessionRuntime(Box::new(
            may_client::client::SessionRuntimeEvent {
                session_id: "test".to_string(),
                runtime: may_client::client::SessionRuntimeSnapshot::default(),
            },
        )))
        .expect("resolved runtime snapshot");
        assert!(matches!(app.mode, crate::AppMode::Chat));
    }

    #[tokio::test]
    async fn a_request_resolved_elsewhere_closes_the_dialog() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        app.handle_event(waiting_permission_snapshot(Some("p1")))
            .expect("snapshot");
        app.open_waiting_permission();
        assert!(matches!(app.mode, crate::AppMode::PermissionConfirm(_)));
        app.handle_event(waiting_permission_snapshot(None))
            .expect("resolved snapshot");
        assert!(matches!(app.mode, crate::AppMode::Chat));
        // A later, different request still opens its own dialog.
        app.handle_event(waiting_permission_snapshot(Some("p2")))
            .expect("next snapshot");
        app.open_waiting_permission();
        assert!(matches!(app.mode, crate::AppMode::PermissionConfirm(_)));
    }

    /// The screen as rows of text.
    fn draw_rows(
        terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
        app: &mut App,
    ) -> Vec<String> {
        terminal
            .draw(|frame| crate::ui::render(frame, app))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect()
    }

    fn set_date(app: &mut App, date: &str, zone: &str) {
        let zone = jiff::tz::TimeZone::get(zone).expect("zone");
        let now = date
            .parse::<jiff::civil::DateTime>()
            .expect("datetime")
            .to_zoned_datetime(zone.clone())
            .expect("zoned")
            .timestamp();
        app.new_year.set_date(now, &zone);
    }

    #[tokio::test]
    async fn the_greeting_sits_above_the_input_only_on_new_year_days() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        for zone in ["America/New_York", "Asia/Tokyo"] {
            for (date, shown) in [
                ("2026-12-30T12:00:00", false),
                ("2026-12-31T12:00:00", true),
                ("2027-01-01T12:00:00", true),
                ("2027-01-02T12:00:00", false),
            ] {
                set_date(&mut app, date, zone);
                let rows = draw_rows(&mut terminal, &mut app);
                let greeting = rows
                    .iter()
                    .position(|row| row.contains(crate::new_year::GREETING));
                assert_eq!(greeting.is_some(), shown, "{date} in {zone}");
                if greeting.is_some() {
                    assert!(app.chat_layout.greeting_row().is_some());
                } else {
                    assert_eq!(app.chat_layout.greeting_row(), None);
                }
            }
        }
    }

    #[tokio::test]
    async fn fireworks_start_and_end_early_leave_the_chat_as_it_was() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.chat.push_user("hello", Vec::new(), 0);
        app.input = "draft".to_string();
        app.cursor = 5;
        set_date(&mut app, "2026-12-31T12:00:00", "America/New_York");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        let before = draw_rows(&mut terminal, &mut app);
        let scroll = app.scroll;

        // Ctrl+F starts them; the animation paints over the chat.
        app.handle_key(KeyCode::Char('f'), KeyModifiers::CONTROL)
            .expect("key");
        assert!(app.new_year.animating());
        for _ in 0..10 {
            app.new_year.tick();
        }
        assert_ne!(draw_rows(&mut terminal, &mut app), before, "sparks drawn");

        // Any key ends them early and is not typed.
        press(&mut app, KeyCode::Char('x'));
        assert!(!app.new_year.animating());
        assert_eq!(app.input, "draft");
        assert_eq!(app.scroll, scroll);
        assert_eq!(draw_rows(&mut terminal, &mut app), before);

        // A click on the greeting starts them; a click anywhere ends them.
        let row = app.chat_layout.greeting_row().expect("greeting row");
        let area = app.chat_area;
        let screen_row = area.y
            + u16::try_from(row + app.chat_layout.top_padding() - app.effective_scroll())
                .expect("row");
        let click = |kind| crossterm::event::MouseEvent {
            kind,
            column: area.x + 2,
            row: screen_row,
            modifiers: KeyModifiers::NONE,
        };
        let down = crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left);
        app.handle_mouse(click(down)).expect("mouse");
        assert!(app.new_year.animating(), "clicking the greeting plays them");
        app.handle_mouse(click(down)).expect("mouse");
        assert!(!app.new_year.animating());
        assert_eq!(draw_rows(&mut terminal, &mut app), before);

        // They end by themselves.
        app.new_year.start();
        for _ in 0..crate::new_year::Fireworks::FRAMES {
            app.new_year.tick();
        }
        assert!(!app.new_year.animating());
        assert_eq!(draw_rows(&mut terminal, &mut app), before);
    }

    #[tokio::test]
    async fn ctrl_f_does_nothing_off_new_year_days() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        set_date(&mut app, "2026-12-30T12:00:00", "Asia/Tokyo");
        app.handle_key(KeyCode::Char('f'), KeyModifiers::CONTROL)
            .expect("key");
        assert!(!app.new_year.animating());
    }

    #[test]
    fn truman_model_patch_state_switches_only_the_simulator_model() {
        let model = "openai::gpt-5"
            .parse::<may_protocol::model_selector::ModelSelector>()
            .expect("selector");
        assert_eq!(
            truman_model_patch_state(None, Some("A simulated world"), model.clone()),
            Some(may_protocol::truman::TrumanModeState {
                prompt: "A simulated world".to_string(),
                model: model.clone(),
                effort: None,
            })
        );

        let active = may_protocol::truman::TrumanModeState {
            prompt: "A simulated world".to_string(),
            model: "anthropic::claude-test"
                .parse::<may_protocol::model_selector::ModelSelector>()
                .expect("selector"),
            effort: Some(aither_core::llm::model::ReasoningEffort::High),
        };
        assert_eq!(
            truman_model_patch_state(Some(&active), None, model.clone()),
            Some(may_protocol::truman::TrumanModeState {
                model: model.clone(),
                ..active
            })
        );
        assert_eq!(truman_model_patch_state(None, None, model), None);
    }

    async fn effort_app(dir: &std::path::Path) -> App {
        let (mut app, _) = app_with_session(dir).await;
        app.current_effort = Some("medium".to_string());
        app.effort_ladder = vec!["low", "medium", "high", "max"];
        app.effort_index = app.effort_ladder_index();
        app.mode = crate::AppMode::EffortSelect;
        app
    }

    #[tokio::test]
    async fn effort_arrows_send_nothing_until_enter() {
        let dir = tempfile::tempdir().expect("dir");
        let mut app = effort_app(dir.path()).await;
        assert!(press(&mut app, KeyCode::Right).is_none());
        assert!(press(&mut app, KeyCode::Right).is_none());
        assert!(press(&mut app, KeyCode::Left).is_none());
        assert!(matches!(app.mode, crate::AppMode::EffortSelect));
        assert_eq!(app.current_effort.as_deref(), Some("medium"));
        match press(&mut app, KeyCode::Enter) {
            Some(SendAction::SetEffort(Some(effort))) => assert_eq!(effort, "high"),
            _ => panic!("Enter must apply the highlighted level"),
        }
        assert!(matches!(app.mode, crate::AppMode::Chat));
    }

    #[tokio::test]
    async fn effort_escape_keeps_the_previous_effort() {
        let dir = tempfile::tempdir().expect("dir");
        let mut app = effort_app(dir.path()).await;
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        assert!(press(&mut app, KeyCode::Esc).is_none());
        assert!(matches!(app.mode, crate::AppMode::Chat));
        assert_eq!(app.current_effort.as_deref(), Some("medium"));
        assert_eq!(app.effective_effort(), "medium");
    }

    #[tokio::test]
    async fn an_ephemeral_session_keeps_an_execution_mode_for_materialization() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        let fusion = may_protocol::execution_mode::ExecutionMode::Fusion {
            sidekick_model: "anthropic::claude-test"
                .parse::<may_protocol::model_selector::ModelSelector>()
                .expect("selector"),
        };

        assert!(app.set_ephemeral_execution_mode(fusion.clone()));
        assert_eq!(app.session_runtime.execution_mode, fusion);
        assert_eq!(
            app.session_manager
                .current()
                .and_then(|session| session.execution_mode.clone()),
            Some(fusion.clone())
        );

        if let Some(session) = app.session_manager.current_mut() {
            session.persisted = true;
        }
        assert!(
            !app.set_ephemeral_execution_mode(
                may_protocol::execution_mode::ExecutionMode::Standard
            )
        );
        assert_eq!(
            app.session_manager
                .current()
                .and_then(|session| session.execution_mode.clone()),
            Some(fusion)
        );
    }

    #[tokio::test]
    async fn fusion_without_a_default_opens_the_sidekick_model_picker() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        app.input = "/fusion".to_string();
        app.cursor = app.input.len();

        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert!(matches!(app.mode, crate::AppMode::ModelSelect));
        assert_eq!(app.model_select_purpose, ModelSelectPurpose::FusionSidekick);

        let screen = session_screen(&mut app).join("\n");
        assert!(screen.contains("Select Fusion Sidekick Model"), "{screen}");

        match press(&mut app, KeyCode::Enter) {
            Some(SendAction::ToggleFusion(Some(model))) => {
                assert_eq!(model, "anthropic::claude-test");
            }
            other => panic!("Enter must enable Fusion with the highlighted model, got {other:?}"),
        }
        assert!(matches!(app.mode, crate::AppMode::Chat));
    }

    #[tokio::test]
    async fn fusion_palette_command_without_a_default_opens_the_picker() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;

        assert!(
            app.execute_slash_command(crate::slash::SlashCommand::Fusion)
                .is_none()
        );
        assert!(matches!(app.mode, crate::AppMode::ModelSelect));
        assert_eq!(app.model_select_purpose, ModelSelectPurpose::FusionSidekick);
    }

    #[tokio::test]
    async fn fusion_with_a_default_keeps_the_direct_toggle() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        app.config.experimental.fusion_sidekick_model = Some(
            "anthropic::claude-test"
                .parse::<may_protocol::model_selector::ModelSelector>()
                .expect("selector"),
        );
        app.input = "/fusion".to_string();
        app.cursor = app.input.len();

        match press(&mut app, KeyCode::Enter) {
            Some(SendAction::ToggleFusion(None)) => {}
            other => panic!("a configured default must keep the direct toggle, got {other:?}"),
        }
        assert!(matches!(app.mode, crate::AppMode::Chat));
    }

    #[tokio::test]
    async fn fusion_model_opens_the_picker_even_with_a_default() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        app.config.experimental.fusion_sidekick_model = Some(
            "anthropic::claude-test"
                .parse::<may_protocol::model_selector::ModelSelector>()
                .expect("selector"),
        );
        app.input = "/fusion model".to_string();
        app.cursor = app.input.len();

        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert!(matches!(app.mode, crate::AppMode::ModelSelect));
        assert_eq!(app.model_select_purpose, ModelSelectPurpose::FusionSidekick);
        assert_eq!(
            app.model_select_current().as_deref(),
            Some("anthropic::claude-test")
        );
    }

    #[tokio::test]
    async fn active_fusion_bare_command_toggles_off() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        app.session_runtime.execution_mode = may_protocol::execution_mode::ExecutionMode::Fusion {
            sidekick_model: "anthropic::claude-test"
                .parse::<may_protocol::model_selector::ModelSelector>()
                .expect("selector"),
        };
        app.input = "/fusion".to_string();
        app.cursor = app.input.len();

        match press(&mut app, KeyCode::Enter) {
            Some(SendAction::ToggleFusion(None)) => {}
            other => panic!("active Fusion must toggle off, got {other:?}"),
        }
        assert!(matches!(app.mode, crate::AppMode::Chat));
    }

    #[tokio::test]
    async fn fusion_selector_arguments_stay_direct_and_queries_use_the_picker() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        app.input = "/fusion anthropic::claude-other".to_string();
        app.cursor = app.input.len();
        match press(&mut app, KeyCode::Enter) {
            Some(SendAction::ToggleFusion(Some(model))) => {
                assert_eq!(model, "anthropic::claude-other");
            }
            other => panic!("an explicit selector must reach the daemon directly, got {other:?}"),
        }

        app.input = "/fusion claude".to_string();
        app.cursor = app.input.len();
        match press(&mut app, KeyCode::Enter) {
            Some(SendAction::ToggleFusion(Some(model))) => {
                assert_eq!(model, "anthropic::claude-test");
            }
            other => panic!("a lone query hit must select like the model picker, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn truman_effort_uses_the_simulator_ladder_and_applies_to_truman() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        app.session_runtime.truman = Some(may_protocol::truman::TrumanModeState {
            prompt: "A simulated world".to_string(),
            model: "anthropic::claude-test"
                .parse::<may_protocol::model_selector::ModelSelector>()
                .expect("selector"),
            effort: Some(aither_core::llm::model::ReasoningEffort::Low),
        });
        app.family_effort_rungs.insert(
            ("anthropic".to_string(), "claude-test".to_string()),
            vec!["low", "high"],
        );
        app.input = "/truman effort".to_string();
        app.cursor = app.input.len();

        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert!(matches!(app.mode, crate::AppMode::EffortSelect));
        assert_eq!(app.effort_select_purpose, EffortSelectPurpose::Truman);
        assert_eq!(app.effort_ladder, vec!["low", "high"]);
        assert_eq!(app.effort_index, 0, "the current Truman effort is selected");

        assert!(press(&mut app, KeyCode::Right).is_none());
        match press(&mut app, KeyCode::Enter) {
            Some(SendAction::SetTrumanEffort(effort)) => assert_eq!(effort, "high"),
            other => panic!("Enter must apply the Truman effort, got {other:?}"),
        }
        assert!(matches!(app.mode, crate::AppMode::Chat));
        assert_eq!(app.effort_select_purpose, EffortSelectPurpose::Session);
    }

    #[tokio::test]
    async fn truman_effort_without_truman_model_stays_in_chat() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        app.input = "/truman effort".to_string();
        app.cursor = app.input.len();

        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert!(matches!(app.mode, crate::AppMode::Chat));
        assert_eq!(app.effort_select_purpose, EffortSelectPurpose::Session);
    }

    #[tokio::test]
    async fn truman_effort_opens_before_activation_with_the_configured_default() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app_with_session(dir.path()).await;
        app.config.experimental.truman_model = Some(
            "anthropic::claude-test"
                .parse::<may_protocol::model_selector::ModelSelector>()
                .expect("selector"),
        );
        app.config.experimental.truman_effort =
            Some(aither_core::llm::model::ReasoningEffort::High);
        app.family_effort_rungs.insert(
            ("anthropic".to_string(), "claude-test".to_string()),
            vec!["low", "high"],
        );
        app.input = "/truman effort".to_string();
        app.cursor = app.input.len();

        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert!(matches!(app.mode, crate::AppMode::EffortSelect));
        assert_eq!(app.effort_select_purpose, EffortSelectPurpose::Truman);
        assert_eq!(app.effort_index, 1, "the configured default is selected");
    }

    #[tokio::test]
    async fn effort_panel_is_drawn_with_the_marker_under_the_heading() {
        let dir = tempfile::tempdir().expect("dir");
        let mut app = effort_app(dir.path()).await;
        let screen = session_screen(&mut app).join("\n");
        assert!(screen.contains("Effort"), "{screen}");
        assert!(screen.contains("▲"), "{screen}");
        assert!(screen.contains("Esc to cancel"), "{screen}");
    }

    fn background_job(status: aither_sandbox::JobStatus) -> aither_sandbox::JobInfo {
        aither_sandbox::JobInfo {
            pid: 4242,
            execution_key: "key".to_string(),
            script: "sleep 300".to_string(),
            interpreter: aither_sandbox::Interpreter::Shell,
            mode: aither_sandbox::SandboxMode::Sandboxed,
            started_at: std::time::Instant::now(),
            status,
            output_path: None,
            place: aither_sandbox::JobPlace::Host,
            timeout: None,
            pty: false,
            file_monitor: false,
        }
    }

    /// With no turn in flight, quitting asks first while a background command
    /// still runs, and quits at once once it finished.
    #[tokio::test]
    async fn quitting_asks_while_only_a_background_command_runs() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        assert!(!app.agent_busy(), "no turn is in flight");

        app.handle_event(AppEvent::BackgroundLoaded {
            jobs: vec![background_job(aither_sandbox::JobStatus::Running)],
            subagents: Vec::new(),
            pipelines: Vec::new(),
        })
        .expect("background event");
        assert!(app.request_quit().is_none(), "the quit waits for an answer");
        assert!(matches!(app.mode, crate::AppMode::QuitConfirm(_)));
        let screen = session_screen(&mut app).join("\n");
        assert!(
            screen.contains("Keep it running in the background"),
            "{screen}"
        );
        assert!(screen.contains("Stop the agent, then quit"), "{screen}");
        assert!(matches!(
            app.handle_event(AppEvent::Key(KeyCode::Char('s'), KeyModifiers::NONE))
                .expect("key event"),
            Some(SendAction::StopAgentAndQuit)
        ));

        app.mode = crate::AppMode::Chat;
        app.handle_event(AppEvent::BackgroundLoaded {
            jobs: vec![background_job(aither_sandbox::JobStatus::Completed {
                exit_code: 0,
                delivery: aither_sandbox::Delivery::Taken,
            })],
            subagents: Vec::new(),
            pipelines: Vec::new(),
        })
        .expect("background event");
        assert!(matches!(app.request_quit(), Some(SendAction::Quit)));
    }

    /// What the composer must treat as one character: a ZWJ family emoji, a
    /// flag (two regional indicators), a letter with a combining accent and
    /// one character each of Chinese, Japanese and Korean, with the cells the
    /// renderer draws for it.
    const COMPOSER_CLUSTERS: [(&str, &str, usize); 6] = [
        (
            "zwj family",
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
            2,
        ),
        ("flag", "\u{1F1E8}\u{1F1E6}", 2),
        ("combining accent", "e\u{0301}", 1),
        ("chinese", "中", 2),
        ("japanese", "あ", 2),
        ("korean", "한", 2),
    ];

    async fn composer_with(dir: &std::path::Path, text: &str, cursor: usize) -> App {
        let (mut app, _id) = app_with_session(dir).await;
        app.input = text.to_string();
        app.cursor = cursor;
        app
    }

    #[tokio::test]
    async fn left_and_right_move_one_grapheme() {
        for (name, cluster, _) in COMPOSER_CLUSTERS {
            let dir = tempfile::tempdir().expect("dir");
            let text = format!("a{cluster}b");
            let mut app = composer_with(dir.path(), &text, 0).await;
            let stops = [0, 1, 1 + cluster.len(), text.len()];
            for stop in &stops[1..] {
                press(&mut app, KeyCode::Right);
                assert_eq!(app.cursor, *stop, "{name}: Right");
            }
            press(&mut app, KeyCode::Right);
            assert_eq!(app.cursor, text.len(), "{name}: Right at the end");
            for stop in stops[..3].iter().rev() {
                press(&mut app, KeyCode::Left);
                assert_eq!(app.cursor, *stop, "{name}: Left");
            }
            press(&mut app, KeyCode::Left);
            assert_eq!(app.cursor, 0, "{name}: Left at the start");
        }
    }

    #[tokio::test]
    async fn backspace_and_delete_remove_one_whole_grapheme() {
        for (name, cluster, _) in COMPOSER_CLUSTERS {
            let dir = tempfile::tempdir().expect("dir");
            let text = format!("a{cluster}b");
            let mut app = composer_with(dir.path(), &text, 1 + cluster.len()).await;
            press(&mut app, KeyCode::Backspace);
            assert_eq!(
                (app.input.as_str(), app.cursor),
                ("ab", 1),
                "{name}: Backspace"
            );

            let mut app = composer_with(dir.path(), &text, 1).await;
            press(&mut app, KeyCode::Delete);
            assert_eq!(
                (app.input.as_str(), app.cursor),
                ("ab", 1),
                "{name}: Delete"
            );
        }
    }

    #[tokio::test]
    async fn typed_clusters_are_one_backspace() {
        for (name, cluster, _) in COMPOSER_CLUSTERS {
            let dir = tempfile::tempdir().expect("dir");
            let (mut app, _id) = app_with_session(dir.path()).await;
            for c in cluster.chars() {
                press(&mut app, KeyCode::Char(c));
            }
            assert_eq!(app.cursor, cluster.len(), "{name}: cursor after typing");
            press(&mut app, KeyCode::Backspace);
            assert_eq!((app.input.as_str(), app.cursor), ("", 0), "{name}");
        }
    }

    #[tokio::test]
    async fn pasting_keeps_the_cursor_on_a_boundary() {
        let dir = tempfile::tempdir().expect("dir");
        let flag = "\u{1F1E8}\u{1F1E6}";
        let mut app = composer_with(dir.path(), "ab", 1).await;
        assert!(app.handle_bracketed_paste(flag.to_string()).is_none());
        assert_eq!(app.input, format!("a{flag}b"));
        assert_eq!(app.cursor, 1 + flag.len());
        press(&mut app, KeyCode::Backspace);
        assert_eq!((app.input.as_str(), app.cursor), ("ab", 1));
    }

    #[tokio::test]
    async fn short_multiline_cjk_paste_inserts_inline_without_attaching() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        // Over 200 UTF-8 bytes of Chinese, Japanese, and Korean across lines,
        // well within INLINE_PASTE_CHAR_LIMIT (500 chars).
        let raw = "第一行：你好世界，测试多行粘贴\r\n二行目：こんにちは世界、インライン貼り付け\r三行目：안녕하세요 세계, 멀티라인 붙여넣기";
        assert!(raw.len() > 100);
        let expected = pasted_text::normalize_line_endings(raw.to_string());

        assert!(app.handle_bracketed_paste(raw.to_string()).is_none());
        assert_eq!(app.input, expected);
        assert_eq!(app.cursor, expected.len());
        assert!(app.attachments.is_empty());
        assert!(!app.has_pending_attachments());

        // Same path via `handle_paste_result` (Ctrl+V / clipboard attachment path).
        app.input.clear();
        app.cursor = 0;
        app.handle_paste_result(Ok(ClipboardPasteResult::text(raw.to_string())))
            .await
            .expect("paste result");
        assert_eq!(app.input, expected);
        assert!(app.attachments.is_empty());
    }

    #[tokio::test]
    async fn inline_paste_boundary_is_exactly_500_unicode_chars() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let unit = "你好こんにちは안녕\n"; // 10 Unicode scalar chars
        let at_limit: String = unit
            .chars()
            .cycle()
            .take(pasted_text::INLINE_PASTE_CHAR_LIMIT)
            .collect();
        let over_limit: String = unit
            .chars()
            .cycle()
            .take(pasted_text::INLINE_PASTE_CHAR_LIMIT + 1)
            .collect();

        // 500 chars -> inline, 0 attachments.
        app.handle_bracketed_paste(at_limit.clone());
        assert_eq!(app.input, at_limit);
        assert!(app.attachments.is_empty());

        // 501 chars -> attaches as PastedText with repaste hint.
        app.input.clear();
        app.cursor = 0;
        app.handle_bracketed_paste(over_limit.clone());
        assert_eq!(app.input, "");
        assert_eq!(app.attachments.len(), 1);
        assert!(matches!(
            &app.attachments[0],
            Attachment::PastedText { content, saved_path: None } if content == &over_limit
        ));
        assert_eq!(app.status_text(), Some(STATUS_TEXT_ATTACHED_REPASTE));
    }

    #[tokio::test]
    async fn repasting_attached_text_up_to_10k_inlines_and_cleans_up_file() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.text_manager = Some(TextManager::new(dir.path()));

        // 501..=4000 chars: bracketed first paste attaches; second paste with
        // CRLF line endings via bracketed paste removes attachment & inlines.
        let medium_lf: String = "你好\nこんにちは\n안녕하세요\n"
            .chars()
            .cycle()
            .take(600)
            .collect();
        let medium_crlf = medium_lf.replace('\n', "\r\n");

        app.handle_bracketed_paste(medium_lf.clone());
        assert_eq!(app.input, "");
        assert_eq!(app.attachments.len(), 1);
        assert_eq!(app.status_text(), Some(STATUS_TEXT_ATTACHED_REPASTE));

        app.handle_bracketed_paste(medium_crlf);
        assert_eq!(app.input, medium_lf);
        assert!(app.attachments.is_empty());

        // Exact 10,000 chars (> LARGE_PASTE_THRESHOLD -> saved to file):
        // first paste attaches and writes file; second paste via
        // `handle_paste_result` removes attachment, deletes file, and inlines.
        app.input.clear();
        app.cursor = 0;
        let max_repaste: String = "中文日本語한국어\n"
            .chars()
            .cycle()
            .take(pasted_text::REPASTE_INLINE_CHAR_LIMIT)
            .collect();

        app.handle_bracketed_paste(max_repaste.clone());
        let pending = app.dequeue_pending_paste().expect("queued large paste");
        app.handle_pending_paste(pending).await;
        assert_eq!(app.input, "");
        assert_eq!(app.attachments.len(), 1);
        assert_eq!(app.status_text(), Some(STATUS_TEXT_ATTACHED_REPASTE));
        let saved_path = match &app.attachments[0] {
            Attachment::PastedText {
                content,
                saved_path: Some(path),
            } => {
                assert_eq!(content, &max_repaste);
                path.clone()
            }
            other => panic!("expected saved PastedText attachment, got {other:?}"),
        };
        assert!(async_fs::metadata(&saved_path).await.is_ok());

        // Second paste via `handle_paste_result` (Ctrl+V path).
        app.handle_paste_result(Ok(ClipboardPasteResult::text(max_repaste.clone())))
            .await
            .expect("repaste inline");
        assert_eq!(app.input, max_repaste);
        assert!(app.attachments.is_empty());
        assert!(
            async_fs::metadata(&saved_path).await.is_err(),
            "inlining a saved paste removes its temp file"
        );

        // Also test second paste via `handle_bracketed_paste` on a saved paste.
        app.input.clear();
        app.cursor = 0;
        app.handle_paste_result(Ok(ClipboardPasteResult::text(max_repaste.clone())))
            .await
            .expect("first attach");
        let saved_path_2 = match &app.attachments[0] {
            Attachment::PastedText {
                saved_path: Some(path),
                ..
            } => path.clone(),
            other => panic!("expected saved PastedText, got {other:?}"),
        };
        assert!(async_fs::metadata(&saved_path_2).await.is_ok());

        app.handle_bracketed_paste(max_repaste.clone());
        assert_eq!(app.input, max_repaste);
        assert!(app.attachments.is_empty());
        // Yield briefly so the detached async cleanup finishes removing the file.
        for _ in 0..20 {
            if async_fs::metadata(&saved_path_2).await.is_err() {
                break;
            }
            async_io::Timer::after(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            async_fs::metadata(&saved_path_2).await.is_err(),
            "bracketed repaste removes its saved file asynchronously"
        );
    }

    #[tokio::test]
    async fn paste_over_10k_chars_stays_attached_and_does_not_inline_or_duplicate() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.text_manager = Some(TextManager::new(dir.path()));

        let over_10k: String = "你好こんにちは안녕a\n"
            .chars()
            .cycle()
            .take(pasted_text::REPASTE_INLINE_CHAR_LIMIT + 1)
            .collect();

        // First paste attaches and saves to disk without the repaste hint.
        app.handle_bracketed_paste(over_10k.clone());
        let pending = app.dequeue_pending_paste().expect("queued paste");
        app.handle_pending_paste(pending).await;
        assert_eq!(app.input, "");
        assert_eq!(app.attachments.len(), 1);
        assert_eq!(app.status_text(), Some(STATUS_TEXT_ATTACHED));
        let saved_path = match &app.attachments[0] {
            Attachment::PastedText {
                saved_path: Some(path),
                ..
            } => path.clone(),
            other => panic!("expected saved PastedText, got {other:?}"),
        };

        // Second paste via bracketed paste does NOT inline and does NOT duplicate.
        app.handle_bracketed_paste(over_10k.clone());
        assert_eq!(app.input, "");
        assert_eq!(app.attachments.len(), 1);
        assert!(!app.has_pending_attachments());
        assert_eq!(app.status_text(), Some(STATUS_TEXT_ALREADY_ATTACHED));

        // Second paste via `handle_paste_result` also leaves it attached without duplicating.
        app.handle_paste_result(Ok(ClipboardPasteResult::text(over_10k)))
            .await
            .expect("second paste result");
        assert_eq!(app.input, "");
        assert_eq!(app.attachments.len(), 1);
        assert_eq!(app.status_text(), Some(STATUS_TEXT_ALREADY_ATTACHED));
        assert!(async_fs::metadata(&saved_path).await.is_ok());
    }

    #[tokio::test]
    async fn multiline_inline_composer_draws_tracks_cursor_clicks_and_navigates() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let text = "你好世界\nこんにちは\n안녕하세요";
        app.handle_bracketed_paste(text.to_string());
        assert_eq!(app.input, text);
        assert_eq!(app.cursor, text.len());

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        let rows = draw_rows(&mut terminal, &mut app);
        assert!(
            rows.iter().any(|r| r.replace(' ', "").contains("你好世界")),
            "{rows:#?}"
        );
        assert!(
            rows.iter()
                .any(|r| r.replace(' ', "").contains("こんにちは")),
            "{rows:#?}"
        );
        assert!(
            rows.iter()
                .any(|r| r.replace(' ', "").contains("안녕하세요")),
            "{rows:#?}"
        );

        let (input_start, input_rows) = app.chat_layout.input_span().expect("input span");
        assert_eq!(input_rows, 3);

        // Cursor at end of line 2 ("안녕하세요", width 10).
        let end_cursor = terminal.get_cursor_position().expect("cursor");
        assert_eq!(
            usize::from(end_cursor.x - app.chat_area.x),
            unicode_width::UnicodeWidthStr::width("안녕하세요")
        );

        // Up arrow moves from line 2 to line 1 ("こんにちは", width 10), one row higher.
        press(&mut app, KeyCode::Up);
        assert_eq!(app.cursor, "你好世界\nこんにちは".len());
        draw_rows(&mut terminal, &mut app);
        let up_cursor = terminal.get_cursor_position().expect("cursor");
        assert_eq!(up_cursor.y + 1, end_cursor.y);
        assert_eq!(
            usize::from(up_cursor.x - app.chat_area.x),
            unicode_width::UnicodeWidthStr::width("こんにちは")
        );

        // Clicking row 1 col 4 places the caret right after "こん".
        let row1_screen = app.chat_area.y
            + u16::try_from(
                input_start + 1 + app.chat_layout.top_padding() - app.effective_scroll(),
            )
            .expect("row");
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: app.chat_area.x + 4,
            row: row1_screen,
            modifiers: KeyModifiers::NONE,
        })
        .expect("mouse");
        assert_eq!(app.cursor, "你好世界\nこん".len());

        // Enter submits the multiline prompt intact.
        let Some(SendAction::Send(sent)) = press(&mut app, KeyCode::Enter) else {
            panic!("Enter sends the multiline message");
        };
        assert_eq!(sent.content, text);
        assert!(sent.attachments.is_empty());
        assert_eq!(app.input, "");
        assert_eq!(app.cursor, 0);
    }

    /// Click the input row `column` cells into the drawn text.
    fn click_input(
        app: &mut App,
        terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
        column: u16,
    ) {
        draw_rows(terminal, app);
        let (row, _) = app.chat_layout.input_span().expect("input row");
        let area = app.chat_area;
        let screen_row = area.y
            + u16::try_from(row + app.chat_layout.top_padding() - app.effective_scroll())
                .expect("row");
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: area.x + column,
            row: screen_row,
            modifiers: KeyModifiers::NONE,
        })
        .expect("mouse");
    }

    #[tokio::test]
    async fn clicking_places_the_caret_on_the_grapheme_under_the_pointer() {
        for (name, cluster, width) in COMPOSER_CLUSTERS {
            let dir = tempfile::tempdir().expect("dir");
            let text = format!("a{cluster}b");
            let mut app = composer_with(dir.path(), &text, 0).await;
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))
                .expect("terminal");
            let width = u16::try_from(width).expect("width");
            // (column clicked, cursor expected)
            let cases = [
                (0, 0),
                (1, 1),
                (1 + width - 1, 1),
                (1 + width, 1 + cluster.len()),
                (2 + width, text.len()),
                (40, text.len()),
            ];
            for (column, expected) in cases {
                click_input(&mut app, &mut terminal, column);
                assert_eq!(app.cursor, expected, "{name}: click at column {column}");
            }
        }
    }

    /// Chinese, Japanese and Korean text and a thumbs-up with a skin tone
    /// (two scalar values, one cluster).
    const EDITED_TEXTS: [&str; 4] = ["你好世界", "こんにちは", "안녕하세요", "👍🏽"];

    /// The Models section with its first tier's text field open and empty.
    async fn config_text_edit(dir: &std::path::Path) -> App {
        let (mut app, _id) = app_with_session(dir).await;
        app.mode = AppMode::Config;
        app.config_state.section = crate::state::ConfigSection::Models;
        app.config_state.selected = 0;
        app.config_state.start_text_edit("");
        app
    }

    fn edited(app: &App) -> (String, usize) {
        let (input, cursor) = app.config_state.edit_text().expect("text edit");
        (input.to_string(), cursor)
    }

    #[tokio::test]
    async fn config_text_edit_types_moves_and_deletes_by_grapheme() {
        use unicode_segmentation::UnicodeSegmentation as _;

        for text in EDITED_TEXTS {
            let dir = tempfile::tempdir().expect("dir");
            let mut app = config_text_edit(dir.path()).await;
            for c in text.chars() {
                press(&mut app, KeyCode::Char(c));
            }
            assert_eq!(
                edited(&app),
                (text.to_string(), text.len()),
                "{text}: typed"
            );

            let clusters: Vec<&str> = text.graphemes(true).collect();
            let (first, last) = (clusters[0], clusters[clusters.len() - 1]);

            press(&mut app, KeyCode::Left);
            assert_eq!(edited(&app).1, text.len() - last.len(), "{text}: Left");
            press(&mut app, KeyCode::Right);
            assert_eq!(edited(&app).1, text.len(), "{text}: Right");
            press(&mut app, KeyCode::Home);
            assert_eq!(edited(&app).1, 0, "{text}: Home");
            press(&mut app, KeyCode::Right);
            assert_eq!(edited(&app).1, first.len(), "{text}: Right from Home");
            press(&mut app, KeyCode::End);
            assert_eq!(edited(&app).1, text.len(), "{text}: End");

            press(&mut app, KeyCode::Backspace);
            assert_eq!(
                edited(&app),
                (
                    text[..text.len() - last.len()].to_string(),
                    text.len() - last.len()
                ),
                "{text}: Backspace"
            );
            press(&mut app, KeyCode::Home);
            press(&mut app, KeyCode::Delete);
            let middle: String = clusters
                .iter()
                .skip(1)
                .take(clusters.len().saturating_sub(2))
                .copied()
                .collect();
            assert_eq!(edited(&app), (middle, 0), "{text}: Delete");
        }
    }

    #[tokio::test]
    async fn config_text_edit_inserts_in_the_middle_of_cjk_text() {
        let dir = tempfile::tempdir().expect("dir");
        let mut app = config_text_edit(dir.path()).await;
        for c in "你好世界".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Char('こ'));
        press(&mut app, KeyCode::Char('한'));
        assert_eq!(edited(&app), ("你好こ한世界".to_string(), 12));
        assert!(app.handle_bracketed_paste("안녕".to_string()).is_none());
        assert_eq!(edited(&app), ("你好こ한안녕世界".to_string(), 18));
    }

    #[tokio::test]
    async fn config_text_edit_draws_the_text_and_puts_the_caret_after_it() {
        for text in EDITED_TEXTS {
            let dir = tempfile::tempdir().expect("dir");
            let mut app = config_text_edit(dir.path()).await;
            for c in text.chars() {
                press(&mut app, KeyCode::Char(c));
            }
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30))
                .expect("terminal");
            let rows = draw_rows(&mut terminal, &mut app);
            assert!(
                rows.iter().any(|row| row.replace(' ', "").contains(text)),
                "{text}: {rows:#?}"
            );
            let end = terminal.get_cursor_position().expect("cursor");

            press(&mut app, KeyCode::Home);
            draw_rows(&mut terminal, &mut app);
            let home = terminal.get_cursor_position().expect("cursor");
            assert_eq!(
                usize::from(end.x - home.x),
                unicode_width::UnicodeWidthStr::width(text),
                "{text}: caret columns"
            );
        }
    }

    #[tokio::test]
    async fn custom_provider_form_edits_each_field_by_grapheme() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.mode = AppMode::Config;
        app.config_state.edit_mode = ConfigEditMode::CustomProvider {
            focused_field: 0,
            name: String::new(),
            base_url: "https://例え.jp/안녕".to_string(),
            api_key: "👍🏽あ".to_string(),
            cursor: 0,
            editing_existing: false,
            original_name: None,
        };
        let state = |app: &App| match &app.config_state.edit_mode {
            ConfigEditMode::CustomProvider {
                name,
                base_url,
                api_key,
                cursor,
                focused_field,
                ..
            } => (
                *focused_field,
                name.clone(),
                base_url.clone(),
                api_key.clone(),
                *cursor,
            ),
            other => panic!("unexpected mode {other:?}"),
        };
        for c in "你好".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Backspace);
        assert_eq!(state(&app).1, "好");
        assert_eq!(state(&app).4, 0);

        // Moving to the API key puts the caret at its end, a byte offset.
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Tab);
        let (field, _, _, key, cursor) = state(&app);
        assert_eq!((field, cursor), (2, key.len()));
        press(&mut app, KeyCode::Left);
        assert_eq!(state(&app).4, "👍🏽".len());
        press(&mut app, KeyCode::Left);
        assert_eq!(state(&app).4, 0);
        press(&mut app, KeyCode::Delete);
        assert_eq!(state(&app).3, "あ");
        press(&mut app, KeyCode::End);
        press(&mut app, KeyCode::Backspace);
        assert_eq!((state(&app).3, state(&app).4), (String::new(), 0));

        // The API key field is drawn masked: one star per grapheme.
        for c in "👍🏽한".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 60)).expect("terminal");
        let rows = draw_rows(&mut terminal, &mut app);
        assert!(
            rows.iter().any(|row| row.contains("**")),
            "{:?} {rows:#?}",
            state(&app)
        );
        assert!(rows.iter().all(|row| !row.contains('한')), "{rows:#?}");
    }

    #[test]
    fn a_double_click_spot_is_one_character_wide() {
        let line = "你好 こんにちは";
        assert!(same_click_spot(line, 3, 3));
        assert!(same_click_spot(line, 0, 3));
        assert!(same_click_spot(line, 3, 0));
        assert!(!same_click_spot(line, 0, 6));
        // Off a char boundary there is no spot.
        assert!(!same_click_spot(line, 1, 3));
    }

    #[tokio::test]
    async fn open_rewind_picker_syncs_indices_past_pre_user_rows_and_skips_unpersisted() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;

        // Unpersisted prompt while DB only holds an ask_user_request row at index 0.
        app.chat.push_user("Hi", Vec::new(), 0);
        app.session_manager
            .record_unpersisted(may_protocol::session_messages::ChatMessage {
                id: Some(1),
                role: MessageRole::AskUserRequest,
                content: String::new(),
                attachments: Vec::new(),
                timestamp: None,
                tool_call_id: None,
                stats: None,
                reasoning: Vec::new(),
                tool_calls: Vec::new(),
                translation: None,
                reading: None,
                card: None,
                thinking: None,
            });
        assert!(
            !app.open_rewind_picker(),
            "unpersisted prompt must not be offered as a rewind target"
        );

        // Once the daemon persists ask_user_response + user("Hi") + extra unpersisted prompt:
        app.session_manager
            .record_unpersisted(may_protocol::session_messages::ChatMessage::user("Hi"));
        app.chat.push_user("pending", Vec::new(), 0);
        assert!(app.open_rewind_picker());
        let AppMode::Rewind(state) = &app.mode else {
            panic!("expected rewind mode");
        };
        assert_eq!(state.targets.len(), 1);
        assert_eq!(state.targets[0].content, "Hi");
        assert_eq!(state.targets[0].history_index, 1);
        assert_eq!(
            app.chat
                .prompt_rewind_payload(1)
                .as_ref()
                .map(|(c, _)| c.as_str()),
            Some("Hi")
        );
    }

    #[tokio::test]
    async fn sandbox_slash_command_is_hidden_until_session_has_messages() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        assert!(!app.sandbox_available());

        for c in "/sand".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert!(
            !app.completion.labels().contains(&"/sandbox"),
            "empty session must not offer /sandbox: {:?}",
            app.completion.labels()
        );

        app.input.clear();
        app.cursor = 0;
        app.update_completion_state();
        app.chat.push_user("hello", Vec::new(), 0);
        assert!(app.sandbox_available());

        for c in "/sand".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert!(
            app.completion.labels().contains(&"/sandbox"),
            "session with messages must offer /sandbox: {:?}",
            app.completion.labels()
        );
    }

    #[tokio::test]
    async fn sandbox_errors_land_in_chat_stream() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;

        app.input = "/sandbox".to_string();
        app.cursor = app.input.len();
        let action = app.handle_chat_key(KeyCode::Enter);
        assert!(action.is_none());
        let rows = draw_rows(
            &mut ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20))
                .expect("terminal"),
            &mut app,
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("No sandbox exists before the session has messages")),
            "error should render in chat stream: {rows:#?}"
        );

        let missing = dir.path().join("does-not-exist");
        let err = super::open_sandbox_dir(&missing).expect_err("missing dir must fail");
        assert!(err.contains("does-not-exist"), "{err}");

        app.handle_event(AppEvent::SandboxOpenFailed(err))
            .expect("handle event");
        let rows = draw_rows(
            &mut ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20))
                .expect("terminal"),
            &mut app,
        );
        assert!(
            rows.iter().any(|row| row.contains("does-not-exist")),
            "async sandbox open error should render in chat stream: {rows:#?}"
        );
    }

    #[tokio::test]
    async fn hovering_and_clicking_pipeline_stages_never_folds_command() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use may_client::client::background::{
            WireDelivery, WireJobStatus, WirePipeline, WirePipelineStage, WireStageStatus,
        };

        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.chat.push_tool(
            "call:pipe".to_string(),
            crate::ui::chat::ToolDisplay::Terminal {
                description: "检查命令 Check ビルド 검사".to_string(),
                command: "issue list 2>&1 | head -40\npr list 2>&1 | head -40".to_string(),
                mode: aither_sandbox::SandboxMode::Sandboxed,
                location: None,
                interpreter: aither_sandbox::Interpreter::Shell,
                reading: None,
                card: None,
                status: crate::ui::chat::ToolStatus::Done,
                output: Some(
                    crate::ui::chat::TerminalCallInfo::new(
                        "issue list 2>&1 | head -40\npr list 2>&1 | head -40".to_string(),
                    )
                    .with_output("no issues\n".to_string()),
                ),
                diffs: Vec::new(),
                pinned: Some(true),
            },
        );
        app.chat.set_tool_pid("call:pipe", 5001);
        app.chat.sync_pipelines(&[WirePipeline {
            pid: 5001,
            launch_id: 11,
            script: "issue list 2>&1 | head -40\npr list 2>&1 | head -40".to_string(),
            job_status: WireJobStatus::Completed {
                exit_code: 0,
                delivery: WireDelivery::Taken,
            },
            elapsed_ms: 21000,
            expires_at: None,
            active_step: None,
            stages: vec![
                WirePipelineStage {
                    step: 0,
                    command: "issue list 2>&1".to_string(),
                    status: WireStageStatus::Exited { code: 0 },
                    own_duration_ms: Some(17000),
                    retained: true,
                    ui_bytes: 32,
                    total_lines: 1,
                },
                WirePipelineStage {
                    step: 1,
                    command: "head -40".to_string(),
                    status: WireStageStatus::Exited { code: 0 },
                    own_duration_ms: Some(10),
                    retained: false,
                    ui_bytes: 0,
                    total_lines: 0,
                },
                WirePipelineStage {
                    step: 2,
                    command: "pr list 2>&1".to_string(),
                    status: WireStageStatus::Exited { code: 0 },
                    own_duration_ms: Some(4000),
                    retained: true,
                    ui_bytes: 32,
                    total_lines: 1,
                },
                WirePipelineStage {
                    step: 3,
                    command: "head -40".to_string(),
                    status: WireStageStatus::Exited { code: 0 },
                    own_duration_ms: Some(10),
                    retained: false,
                    ui_bytes: 10,
                    total_lines: 1,
                },
            ],
        }]);
        app.chat.append_pipeline_stage_output(
            "call:pipe",
            11,
            0,
            24,
            "\x1b[32mopen issue #1\x1b[0m\n",
        );

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).expect("term");
        let rows = draw_rows(&mut terminal, &mut app);
        let joined = rows.join("\n");
        assert!(joined.contains("$ issue list 2>&1 | head -40"), "{joined}");
        assert!(joined.contains("│ pr list 2>&1 | head -40"), "{joined}");
        assert!(
            !joined.contains("[0]") && !joined.contains("17s") && !joined.contains("<1s"),
            "{joined}"
        );

        let find_cell = |rows: &[String], needle: &str| -> (u16, u16) {
            let y = rows
                .iter()
                .position(|r| r.contains(needle))
                .expect("row containing needle");
            let byte_col = rows[y].find(needle).expect("col");
            let col = unicode_width::UnicodeWidthStr::width(&rows[y][..byte_col]);
            (
                u16::try_from(col).expect("col"),
                u16::try_from(y).expect("y"),
            )
        };

        // Hovering stage 0 highlights its cells with UNDERLINED and sets status hint.
        let (stage0_col, stage0_row) = find_cell(&rows, "issue list");
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: stage0_col,
            row: stage0_row,
            modifiers: KeyModifiers::NONE,
        })
        .expect("hover");
        let hovered_buf = draw_buffer(&mut app, 100, 24);
        assert!(
            hovered_buf[(stage0_col, stage0_row)]
                .modifier
                .contains(ratatui::style::Modifier::UNDERLINED),
            "hovered stage cell must be underlined"
        );
        assert!(
            app.hovered_stage()
                .is_some_and(|h| h.target.step == 0 && h.target.command == "issue list 2>&1")
        );

        // Clicking stage 0 selects it and shows its command + output without folding.
        let click = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(click(
            MouseEventKind::Down(MouseButton::Left),
            stage0_col,
            stage0_row,
        ))
        .expect("down");
        app.handle_mouse(click(
            MouseEventKind::Up(MouseButton::Left),
            stage0_col,
            stage0_row,
        ))
        .expect("up");
        let after_stage0_rows = draw_rows(&mut terminal, &mut app);
        let after_stage0 = after_stage0_rows.join("\n");
        assert!(after_stage0.contains("▸ issue list 2>&1"), "{after_stage0}");
        assert!(after_stage0.contains("open issue #1"), "{after_stage0}");
        assert!(
            after_stage0.contains("$ issue list 2>&1 | head -40"),
            "command must remain expanded: {after_stage0}"
        );

        // Clicking an unretained stage (`head -40` on the first command line) must NOT fold!
        let (col1, row_cmd1) = find_cell(&after_stage0_rows, "head -40");
        app.handle_mouse(click(
            MouseEventKind::Down(MouseButton::Left),
            col1,
            row_cmd1,
        ))
        .expect("down");
        app.handle_mouse(click(MouseEventKind::Up(MouseButton::Left), col1, row_cmd1))
            .expect("up");
        let after_stage1_rows = draw_rows(&mut terminal, &mut app);
        let after_stage1 = after_stage1_rows.join("\n");
        assert!(
            after_stage1.contains("$ issue list 2>&1 | head -40"),
            "unretained stage click must not fold: {after_stage1}"
        );

        // Clicking the header row folds the tool call as expected.
        let (hdr_col, hdr_row) = find_cell(&after_stage1_rows, "Check");
        app.handle_mouse(click(
            MouseEventKind::Down(MouseButton::Left),
            hdr_col,
            hdr_row,
        ))
        .expect("down");
        app.handle_mouse(click(
            MouseEventKind::Up(MouseButton::Left),
            hdr_col,
            hdr_row,
        ))
        .expect("up");
        let folded = draw_rows(&mut terminal, &mut app).join("\n");
        assert!(
            !folded.contains("$ issue list 2>&1 | head -40"),
            "header click should fold: {folded}"
        );
    }

    #[tokio::test]
    async fn cmd_hover_underlines_link_and_cmd_click_opens_it() {
        use crossterm::event::{ModifierKeyCode, MouseButton, MouseEvent, MouseEventKind};
        use std::sync::{Arc, Mutex};

        #[derive(Debug, Default)]
        struct TestOpener(Mutex<Vec<String>>);

        impl crate::ui::links::LinkOpener for TestOpener {
            fn open(&self, uri: &str) {
                self.0.lock().unwrap().push(uri.to_string());
            }
        }

        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let opener = Arc::new(TestOpener::default());
        app.link_opener = opener.clone();
        app.chat
            .push_user("open https://example.com/docs now", Vec::new(), 0);

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20)).expect("term");
        let rows = draw_rows(&mut terminal, &mut app);
        let y = rows
            .iter()
            .position(|r| r.contains("https://example.com/docs"))
            .expect("link row");
        let byte_col = rows[y].find("https://example.com/docs").expect("col");
        let x = u16::try_from(unicode_width::UnicodeWidthStr::width(&rows[y][..byte_col]))
            .expect("col");
        let y = u16::try_from(y).expect("y");

        // Hovering without Cmd or Ctrl does not underline the link.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        })
        .expect("hover");
        let plain_buf = draw_buffer(&mut app, 80, 20);
        assert!(
            !plain_buf[(x, y)]
                .modifier
                .contains(ratatui::style::Modifier::UNDERLINED),
            "plain hover must not underline link"
        );

        // Pressing Cmd underlines the hovered link immediately.
        app.handle_event(AppEvent::ModifierKey {
            key: ModifierKeyCode::LeftSuper,
            pressed: true,
        })
        .expect("cmd press");
        let cmd_buf = draw_buffer(&mut app, 80, 20);
        assert!(
            cmd_buf[(x, y)]
                .modifier
                .contains(ratatui::style::Modifier::UNDERLINED),
            "Cmd+hover must underline link"
        );

        // Clicking while Cmd is held opens the link even though mouse.modifiers is NONE.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        })
        .expect("cmd click");
        assert_eq!(
            *opener.0.lock().unwrap(),
            vec!["https://example.com/docs".to_string()]
        );

        // Releasing Cmd removes the underline.
        app.handle_event(AppEvent::ModifierKey {
            key: ModifierKeyCode::LeftSuper,
            pressed: false,
        })
        .expect("cmd release");
        let released_buf = draw_buffer(&mut app, 80, 20);
        assert!(
            !released_buf[(x, y)]
                .modifier
                .contains(ratatui::style::Modifier::UNDERLINED),
            "releasing Cmd must clear link underline"
        );

        // FocusLost also clears held Cmd so switching windows never sticks it on.
        app.handle_event(AppEvent::ModifierKey {
            key: ModifierKeyCode::RightSuper,
            pressed: true,
        })
        .expect("right cmd press");
        assert!(app.link_open_modifier_active());
        app.handle_event(AppEvent::FocusLost).expect("focus lost");
        assert!(!app.link_open_modifier_active());
    }

    #[tokio::test]
    async fn host_cmd_modifier_underlines_hovered_link_and_opens_on_click() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        #[derive(Debug, Default)]
        struct TestOpener(Mutex<Vec<String>>);

        impl crate::ui::links::LinkOpener for TestOpener {
            fn open(&self, uri: &str) {
                self.0.lock().unwrap().push(uri.to_string());
            }
        }

        #[derive(Debug, Default)]
        struct MockHostModifiers(AtomicBool);

        impl super::HostModifierSource for MockHostModifiers {
            fn open_modifiers(&self) -> KeyModifiers {
                if self.0.load(Ordering::Relaxed) {
                    KeyModifiers::SUPER
                } else {
                    KeyModifiers::NONE
                }
            }
        }

        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let opener = Arc::new(TestOpener::default());
        let host = Arc::new(MockHostModifiers::default());
        app.link_opener = opener.clone();
        app.host_modifiers = host.clone();
        app.chat
            .push_user("open https://example.com/ime-safe now", Vec::new(), 0);

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20)).expect("term");
        let rows = draw_rows(&mut terminal, &mut app);
        let y = rows
            .iter()
            .position(|r| r.contains("https://example.com/ime-safe"))
            .expect("link row");
        let byte_col = rows[y].find("https://example.com/ime-safe").expect("col");
        let x = u16::try_from(unicode_width::UnicodeWidthStr::width(&rows[y][..byte_col]))
            .expect("col");
        let y = u16::try_from(y).expect("y");

        // Plain hover without Cmd held does not underline.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        })
        .expect("hover");
        assert!(!app.refresh_host_open_modifiers());
        let plain_buf = draw_buffer(&mut app, 80, 20);
        assert!(
            !plain_buf[(x, y)]
                .modifier
                .contains(ratatui::style::Modifier::UNDERLINED)
        );

        // Holding Cmd while hovering reports a state change and underlines the link.
        host.0.store(true, Ordering::Relaxed);
        assert!(app.refresh_host_open_modifiers());
        let cmd_buf = draw_buffer(&mut app, 80, 20);
        assert!(
            cmd_buf[(x, y)]
                .modifier
                .contains(ratatui::style::Modifier::UNDERLINED)
        );

        // Cmd+Click opens the link even though the mouse event omits SUPER.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        })
        .expect("cmd click");
        assert_eq!(
            *opener.0.lock().unwrap(),
            vec!["https://example.com/ime-safe".to_string()]
        );

        // Losing focus suppresses host modifiers even while Cmd stays held; regaining restores them.
        app.handle_event(AppEvent::FocusLost).expect("focus lost");
        assert!(!app.refresh_host_open_modifiers());
        assert!(!app.link_open_modifier_active());

        app.handle_event(AppEvent::FocusGained)
            .expect("focus gained");
        assert!(app.refresh_host_open_modifiers());
        assert!(app.link_open_modifier_active());

        // Releasing Cmd clears the underline.
        host.0.store(false, Ordering::Relaxed);
        assert!(app.refresh_host_open_modifiers());
        assert!(!app.link_open_modifier_active());
    }

    #[tokio::test]
    async fn mouse_drag_and_double_click_align_with_rendered_cells() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.chat.push_text("alpha 你好世界 omega");
        app.chat.end_text();

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20)).expect("term");
        let _rows = draw_rows(&mut terminal, &mut app);
        assert!(app.chat_area.x > 0, "rendered chat must have left inset");

        let buf = terminal.backend().buffer();
        let row_text = |y: u16| -> String {
            let mut text = String::new();
            let mut x = 0u16;
            while x < buf.area.width {
                let sym = buf[(x, y)].symbol();
                text.push_str(sym);
                x += u16::try_from(unicode_width::UnicodeWidthStr::width(sym).max(1)).unwrap_or(1);
            }
            text
        };
        let row = (0..buf.area.height)
            .find(|&y| row_text(y).contains("alpha 你好世界 omega"))
            .expect("message row");
        let line_text = row_text(row);
        let cell_x = |needle: &str| -> u16 {
            let byte_col = line_text.find(needle).expect("needle");
            u16::try_from(unicode_width::UnicodeWidthStr::width(
                &line_text[..byte_col],
            ))
            .expect("cell x")
        };

        // Drag across "alpha" from its first cell to the space after it.
        let alpha_x = cell_x("alpha");
        let drag_end_x = alpha_x + 5;
        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), alpha_x, row))
            .expect("down");
        app.handle_mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            drag_end_x,
            row,
        ))
        .expect("drag");
        assert_eq!(app.selected_text().as_deref(), Some("alpha"));
        let sel_buf = draw_buffer(&mut app, 80, 20);
        let sel_bg = ratatui::style::Color::Rgb(70, 90, 130);
        for offset in 0..5 {
            assert_eq!(sel_buf[(alpha_x + offset, row)].bg, sel_bg);
        }
        assert_ne!(sel_buf[(drag_end_x, row)].bg, sel_bg);
        app.handle_mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            drag_end_x,
            row,
        ))
        .expect("up");

        // Double-clicking on the CJK word selects "你好世界" (not shifted right).
        let cjk_x = cell_x("你好世界");
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), cjk_x, row))
            .expect("click1 down");
        app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), cjk_x, row))
            .expect("click1 up");
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), cjk_x, row))
            .expect("click2 down");
        assert_eq!(app.selected_text().as_deref(), Some("你好世界"));
        let cjk_buf = draw_buffer(&mut app, 80, 20);
        for offset in 0..8 {
            assert_eq!(cjk_buf[(cjk_x + offset, row)].bg, sel_bg);
        }
        app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), cjk_x, row))
            .expect("click2 up");

        // Double-clicking on "omega" selects "omega".
        let omega_x = cell_x("omega");
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), omega_x, row))
            .expect("click1 down");
        app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), omega_x, row))
            .expect("click1 up");
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), omega_x, row))
            .expect("click2 down");
        assert_eq!(app.selected_text().as_deref(), Some("omega"));
    }

    #[tokio::test]
    async fn refresh_host_open_modifiers_skips_os_query_when_not_hovering_a_link() {
        use super::HostModifierSource;
        use crossterm::event::{MouseEvent, MouseEventKind};
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug, Default)]
        struct CountingHostModifiers(AtomicUsize);
        impl HostModifierSource for CountingHostModifiers {
            fn open_modifiers(&self) -> KeyModifiers {
                self.0.fetch_add(1, Ordering::Relaxed);
                KeyModifiers::SUPER
            }
        }

        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        let host = std::sync::Arc::new(CountingHostModifiers::default());
        app.host_modifiers = host.clone();
        app.chat.push_text("plain text without links");
        app.chat.end_text();

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20)).expect("term");
        let rows = draw_rows(&mut terminal, &mut app);
        let y = rows
            .iter()
            .position(|r| r.contains("plain text"))
            .expect("text row");
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 4,
            row: u16::try_from(y).expect("y"),
            modifiers: KeyModifiers::NONE,
        })
        .expect("hover");
        assert!(!app.refresh_host_open_modifiers());
        assert_eq!(
            host.0.load(Ordering::Relaxed),
            0,
            "must not query OS modifier flags when pointer is not over a link"
        );
    }

    #[tokio::test]
    async fn esc_withdraws_visible_pending_steer_and_restores_into_input() {
        use super::{PendingMessage, PendingUserMessageMode};
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.processing = true;

        // Visible steer message triggers WithdrawSteer on Esc.
        app.queue.enqueue(PendingMessage {
            id: Some(42),
            content: "focus on parser tests".to_string(),
            hidden_context_xml: None,
            attachments: Vec::new(),
            queued_at: jiff::Timestamp::now(),
            delivery_mode: PendingUserMessageMode::Steer,
            display: None,
        });
        let action = press(&mut app, KeyCode::Esc);
        let Some(SendAction::WithdrawSteer(withdrawn)) = action else {
            panic!("expected WithdrawSteer on Esc, got {action:?}");
        };
        assert_eq!(withdrawn.id, Some(42));
        assert_eq!(withdrawn.content, "focus on parser tests");

        // Restoring into an empty input puts the text straight back.
        let _ = app.queue.take_pending_steer();
        app.restore_withdrawn_steer(withdrawn.clone());
        assert_eq!(app.input, "focus on parser tests");
        assert_eq!(app.cursor, app.input.len());

        // Restoring into a non-empty draft preserves both lines.
        app.input = "extra note".to_string();
        app.cursor = app.input.len();
        app.restore_withdrawn_steer(withdrawn);
        assert_eq!(app.input, "focus on parser tests\nextra note");

        // Hidden system steer reminders must never be withdrawn by Esc.
        app.input.clear();
        app.cursor = 0;
        app.queue.enqueue(PendingMessage {
            id: Some(99),
            content: String::new(),
            hidden_context_xml: Some(
                may_protocol::xml::XmlBlock::parse("<reminder>ok</reminder>").expect("xml"),
            ),
            attachments: Vec::new(),
            queued_at: jiff::Timestamp::now(),
            delivery_mode: PendingUserMessageMode::Steer,
            display: None,
        });
        assert!(app.queue.pending_steer().is_none());
        assert!(press(&mut app, KeyCode::Esc).is_none());
    }

    #[tokio::test]
    async fn alt_enter_queues_message_while_processing_and_tab_does_not() {
        use super::PendingUserMessageMode;
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _id) = app_with_session(dir.path()).await;
        app.processing = true;
        app.input = "run after current turn".to_string();
        app.cursor = app.input.len();

        // Tab no longer queues messages when no completion/suggestion is active.
        assert!(press(&mut app, KeyCode::Tab).is_none());
        assert_eq!(app.input, "run after current turn");

        // Alt+Enter queues the draft with Queue delivery mode.
        let action = app
            .handle_key(KeyCode::Enter, KeyModifiers::ALT)
            .expect("alt+enter");
        let Some(SendAction::EnqueuePending(queued)) = action else {
            panic!("expected EnqueuePending on Alt+Enter while processing, got {action:?}");
        };
        assert_eq!(queued.content, "run after current turn");
        assert_eq!(queued.delivery_mode, PendingUserMessageMode::Queue);
        assert_eq!(app.input, "");

        // Plain Enter still submits as Steer while processing.
        app.input = "steer right now".to_string();
        app.cursor = app.input.len();
        let steer_action = press(&mut app, KeyCode::Enter);
        let Some(SendAction::EnqueuePending(steered)) = steer_action else {
            panic!("expected EnqueuePending on Enter while processing, got {steer_action:?}");
        };
        assert_eq!(steered.delivery_mode, PendingUserMessageMode::Steer);

        // When idle, Alt+Enter sends immediately instead of dropping the draft.
        app.processing = false;
        app.input = "send when idle".to_string();
        app.cursor = app.input.len();
        let idle_action = app
            .handle_key(KeyCode::Enter, KeyModifiers::ALT)
            .expect("alt+enter idle");
        let Some(SendAction::Send(sent)) = idle_action else {
            panic!("expected Send on Alt+Enter while idle, got {idle_action:?}");
        };
        assert_eq!(sent.content, "send when idle");
    }
}
