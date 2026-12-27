//! May agent wrapper around aither-agent.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use aither_agent::{
    Agent, AgentBuilder, AgentError, AgentPath, AnyClock, CompactResult, PromptCache,
};
use aither_core::llm::{
    Attachment as LlmAttachment, Message as LlmMessage,
    model::{Parameters, ReasoningEffort},
};
use aither_sandbox::{
    AnyContainerExec, ContainerShellRuntime, Grants, Interpreter, ShellEvents, SshServer,
};
use executor_core::DefaultExecutor;

use super::agents_md;
use super::compaction_report::CompactionReporter;
use super::compaction_watch::{MayRun, PreCompactionAlert, RunWatch, WindowGauge};
use super::hooks::MayHooks;
use super::imagine::{ImageGeneratorConfig, resolve_image_generator_config};
use super::job_events::{BackgroundWake, JobFact, JobReport, JobReports};
use super::loop_watch::{LoopPattern, LoopWatch};
use super::permission::PermissionApprover;
use super::provider::{ModelSlot, ProviderLlm, resolve_provider_runtime};
use super::runtime_context::{
    RepoCloneEntry, RuntimeSystemContext, SubagentInstructionsInput, build_agents_md_blocks,
    build_browser_context, build_capabilities, build_commands, build_editing, build_efficiency,
    build_environment, build_evidence, build_fusion_lead_context, build_fusion_sidekick_context,
    build_harness, build_identity, build_languages, build_orchestrator_mode_context,
    build_permissions, build_plan_mode_context, build_prepared_tools, build_profile_memories,
    build_profile_persona, build_repo_clones_context, build_session, build_subagent_instructions,
    build_terminal, build_time, build_work, build_workspace_workdirs_context, tag,
};
use crate::agent::browser_tool::BrowserBroker;
use crate::agent::register_tool::RegisterBroker;
use crate::agent::task_tool::TaskRuntimeKind;
use crate::ask_user::AskUserBroker;
use crate::command_policy::{EditBypassNotices, FileReadEpochs, HostCommandNotices, PolicySet};
use crate::config::MayConfig;
use crate::db::{ChatDb, RunFence};
use crate::harness::compact_tool::CompactSignal;
use crate::harness::disk::{AnyDiskReader, SystemDisk, home_volumes};
use crate::harness::host_load::{
    AnyHostReader, HostLoadConfig, HostLoadMonitor, SystemReader, UnwatchedHost,
};
use crate::harness::language::{LanguageAlerts, LanguageGuard, Languages};
use crate::harness::runaway::RunawayGuard;
use crate::harness::working_document::file::DocumentFile;
use crate::harness::working_document::{
    AnyBlockerResolver, AnyWorkTracker, WorkEvents, WorkingDocument,
};
use crate::ipc::{CommandRegistry, CommandRegistryBuilder, SessionShell, ShellSlot};

/// Non-interactive runs wait 5× longer in the foreground (50s normal,
/// 300s under high load) so builds and tests finish inline without
/// churning extra turns on background promotion.
const NON_INTERACTIVE_FOREGROUND_WAIT_SCALE: u32 = 5;
use crate::network_policy::CompiledNetworkPolicy;
use crate::secrets::SecretRedactor;
use crate::session::{SessionId, SessionPaths, SessionPlanState};
use crate::shell::{ShellAssembly, ShellAssemblyError, ShellToolkit};
use crate::subagent::KeepAlive;
use crate::terminal_commands::{
    ImagineCommandConfig, SharedTerminalCommandConfig, SubagentAssembly,
    register_shared_terminal_commands,
};
use crate::terminal_permission_handler::TerminalPermissionHandler;
use crate::tools::ToolEnvironments;
use crate::workspace::Workspace as MayWorkspace;
use crate::workspace_request::WorkspaceRequestBroker;
use may_client::tool_environment_cache::{
    Acquired, HomeBackend, ToolEnvironmentCache, ToolEnvironmentCacheError,
};
use may_protocol::context_dump::ContextDump;

/// How many keep-alives in one run count as idling frequently.
const FREQUENT_IDLE_THRESHOLD: usize = 3;

/// May agent error.
#[derive(Debug, thiserror::Error)]
pub enum MayAgentError {
    /// Config error.
    #[error("Config error: {0}")]
    Config(#[from] crate::config::ConfigError),
    /// Baseline preparation failed before the agent became ready.
    #[error("Baseline tool initialization failed: {0}")]
    ToolInitialization(#[from] crate::tools::ToolRuntimeError),
    /// The session's prepared tool environment could not be acquired.
    #[error(transparent)]
    ToolEnvironment(#[from] ToolEnvironmentCacheError),
    /// The session's shell could not be assembled.
    #[error(transparent)]
    Shell(#[from] ShellAssemblyError),
    /// The stored secrets could not be read, so nothing could be redacted.
    #[error(transparent)]
    Secrets(#[from] crate::secrets::SecretError),
    /// I/O error.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// LLM error.
    #[error("LLM error: {0}")]
    Llm(String),
    /// Sandbox error.
    #[error("Sandbox error: {0}")]
    Sandbox(String),
    /// A delegated worker launch lacked a required dependency.
    #[error("Delegated worker launch failed: {0}")]
    Delegate(String),
    /// Agent error.
    #[error("Agent error: {0}")]
    Agent(#[from] AgentError),
    /// Missing API key.
    #[error("Missing API key: {0}")]
    MissingApiKey(String),
    /// A provider's setup — auth refresh, discovery — produced nothing
    /// within the bound; the same failure a request would have met.
    #[error("provider '{provider_id}' did not respond within {}s during setup", timeout.as_secs())]
    ProviderTimeout {
        /// The provider being built.
        provider_id: String,
        /// The bound that elapsed.
        timeout: std::time::Duration,
    },
    /// Copilot token error.
    #[error("Copilot token error: {0}")]
    CopilotToken(#[from] crate::copilot::CopilotTokenError),
    /// `ChatGPT` auth error.
    #[error("ChatGPT auth error: {0}")]
    ChatgptAuth(#[from] crate::chatgpt::ChatgptAuthError),
    /// xAI Grok auth error.
    #[error("xAI Grok auth error: {0}")]
    GrokAuth(#[from] crate::grok::GrokAuthError),
    /// Workspace config error.
    #[error("Workspace config error: {0}")]
    Workspace(#[from] crate::workspace::WorkspaceConfigError),
    /// Issue backend resolution error.
    #[error("Issue backend error: {0}")]
    Issue(#[from] crate::issue::IssueError),
    /// MCP error.
    #[error("MCP error: {0}")]
    Mcp(#[from] crate::mcp::McpConnectionLoadError),
    /// Terminal command registration error.
    #[error("terminal command error: {0}")]
    Commands(#[from] crate::terminal_commands::TerminalCommandsError),
    /// The session's row could not be read.
    #[error("cannot read the session's repository binding: {0}")]
    SessionRow(#[from] crate::db::ChatDbError),
    /// The session's pool of model-facing ids could not be built.
    #[error("cannot restore the session's model-facing ids: {0}")]
    SessionIds(crate::db::ChatDbError),
    /// The session's stored repository binding is malformed.
    #[error(transparent)]
    Binding(#[from] crate::session::BindingError),
}

/// Execution environment for a `MayAgent`.
///
/// Only `Local` and `Container` are valid home environments. SSH servers
/// attached to the profile are surfaced through `MayAgentConfig::ssh_servers`
/// and reached per-command via the `terminal` tool's `location: <name>`
/// parameter. There is no remote-home variant: remote
/// is a per-invocation routing choice, not a session-level environment.
#[derive(Debug)]
pub enum AgentEnvironment {
    /// Native macOS sandbox via heel.
    Local,
    /// Docker container-based isolation.
    Container {
        /// Container ID from Docker.
        container_id: String,
        /// Route the container uses to reach the host's IPC bridge.
        container_ipc_route: aither_sandbox::HostRoute,
        /// Executor for running commands inside the container.
        container_exec: AnyContainerExec,
        /// Resolved browser CDP endpoint reachable from inside the container.
        browser_cdp_endpoint: Option<String>,
    },
}

/// Makes the reader a session's host load monitor reads in place of this
/// host. A reader is not shared between threads, so the config carries what
/// makes one.
#[derive(Clone)]
pub struct HostReaderSource(Arc<dyn Fn() -> AnyHostReader + Send + Sync>);

impl HostReaderSource {
    /// A source calling `make` for each agent built.
    pub fn new(make: impl Fn() -> AnyHostReader + Send + Sync + 'static) -> Self {
        Self(Arc::new(make))
    }

    fn reader(&self) -> AnyHostReader {
        (self.0)()
    }
}

impl std::fmt::Debug for HostReaderSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostReaderSource")
    }
}

/// Configuration for creating a `MayAgent`.
#[derive(Debug)]
pub struct MayAgentConfig {
    /// The session's subagent tracker; `None` starts a fresh one.
    pub subagent_tracker: Option<may_client::subagent_tracker::SubagentTracker>,
    /// The daemon's connectivity source: the agent abandons a response on
    /// sleep or network loss, and its shell records the outages commands ran
    /// through.
    pub connectivity: aither_connectivity::Connectivity,
    /// Trusted baseline tool distribution used by every configured backend.
    pub tool_distribution: Arc<crate::tools::ToolDistribution>,
    /// Prepared tool environments kept across rebuilds of a session's agent.
    pub tool_environments: ToolEnvironmentCache,
    /// The daemon's machine-wide jobserver pool; this agent's shell and its
    /// subagents' draw their jobs from it.
    pub job_server: crate::jobserver::JobServer,
    /// Scheduling priority applied to commands this agent runs.
    pub command_priority: crate::config::CommandPriority,
    /// The LLM provider.
    pub llm: ProviderLlm,
    /// The concrete model identifier selected for this request.
    pub model_id: String,
    /// Provider ID selected for this request.
    pub provider_id: String,
    /// Fingerprint of the selected provider instance configuration.
    pub provider_fingerprint: u64,
    /// Tier-resolved models for the `ask` terminal command.
    pub ask_models: super::provider::AskTierModels,
    /// Model compaction runs on; `None` compacts on the session model.
    pub compaction_llm: Option<ModelSlot<ProviderLlm>>,
    /// How long the session provider keeps the conversation cached; idle
    /// compaction and reassembly follow it.
    pub cache_lifetime: crate::cache_lifetime::CacheLifetime,
    /// When the conversation is compacted.
    pub context_policy: aither_agent::ContextPolicy,
    /// Time source for idle timing; `None` reads the system clock. Tests set it.
    pub clock: Option<aither_agent::ManualClock>,
    /// Session sandbox directory (the shell's working directory).
    pub sandbox_dir: PathBuf,
    /// May directory (~/.may/).
    pub may_dir: PathBuf,
    /// Host directory where May was launched (read-only in local environments).
    pub cwd: PathBuf,
    /// Session ID.
    pub session_id: SessionId,
    /// Profile this session belongs to.
    pub profile_id: Option<String>,
    /// Maximum iterations.
    pub max_iterations: usize,
    /// The session's communication and working languages.
    pub languages: Languages,
    /// Channel for workspace access requests.
    pub workspace_request_broker: WorkspaceRequestBroker,
    /// Channel for ask user requests.
    pub ask_user_broker: AskUserBroker,
    /// Image generation provider and model.
    pub image_generator: Option<ImageGeneratorConfig>,
    /// Preconfigured SSH servers a `terminal` command names as its `location`.
    pub ssh_servers: Vec<crate::config::SshServerConfig>,
    /// Optional web UI permission approver.
    pub permission_approver: Option<PermissionApprover>,
    /// The daemon's live configuration, read when the agent publishes: the
    /// `[issue_approval]` settings apply as they are saved.
    pub live_config: Option<Arc<arc_swap::ArcSwap<MayConfig>>>,
    /// Discovery and messaging between main agents, when the daemon hosts
    /// the session.
    pub agent_messaging: Option<crate::agent_link::AgentMessaging>,
    /// Execution environment (local heel sandbox or container).
    pub environment: AgentEnvironment,
    /// Active file-editing mode (`patch`, `hashline`, or `hybrid`).
    pub edit_mode: may_protocol::edit_mode::EditMode,
    /// Optional profile persona overlay injected into the agent context.
    pub profile_persona: Option<String>,
    /// Optional profile memories (preference + recency) injected as read-only context.
    pub profile_memories: Option<crate::memory::ProfileMemories>,
    /// Whether reading and saving memories are disabled for the rest of this session.
    pub memory_off: bool,
    /// Whether this session runs non-interactively (no user prompts or `unsafe` approval).
    pub non_interactive: bool,
    /// Whether the model must supply `description` on `terminal` tool calls.
    pub description_policy: aither_sandbox::DescriptionPolicy,
    /// Session-scoped planning workflow state.
    pub plan_state: SessionPlanState,
    /// Session-scoped execution mode, orthogonal to `plan_state`.
    pub execution_mode: crate::session::ExecutionMode,
    /// Global network restriction policy.
    pub network_policy: Option<CompiledNetworkPolicy>,
    /// Optional location info for location-aware profiles.
    pub location: Option<crate::location::LocationInfo>,
    /// Optional broker for `task` command requests.
    pub task_broker: Option<crate::agent::task_tool::TaskBroker>,
    /// The session's prompt queue: a subagent's approval request and a
    /// parked run's result are delivered to the parent through it.
    pub session_prompts: Option<crate::task_wake::SessionPrompts>,
    /// Optional broker for `tunnel` command requests.
    pub tunnel_broker: Option<crate::agent::tunnel_tool::TunnelBroker>,
    /// Optional broker for `browser` command requests.
    pub browser_broker: Option<BrowserBroker>,
    /// Connected ACP agents registered as subagent types, when the daemon
    /// hosts the session.
    pub acp: Option<Arc<super::acp_subagent::AcpHosts>>,
    /// Daemon handles for the `computer` command — a session virtual
    /// desktop exists only on macOS local environments.
    #[cfg(target_os = "macos")]
    pub computer: Option<crate::agent::computer_tool::ComputerHandles>,
    /// Optional broker for `register-skills` command requests.
    pub register_skills_broker: Option<RegisterBroker>,
    /// The user's timezone, stated in the system prompt.
    pub timezone: crate::config::TimeZoneName,
    /// When the agent is told the host is under memory pressure or high
    /// load.
    pub host_load: HostLoadConfig,
    /// Where the load monitor reads the host; `None` reads this host. Tests
    /// set it.
    pub host_reader: Option<HostReaderSource>,
    /// Model context window resolved from provider metadata.
    pub model_context_window: Option<u32>,
    /// Request-level parameters applied to each LLM call for this agent.
    pub request_parameters: Parameters,
    /// Prompt-cache epoch of the agent this one replaces; 0 for a first build.
    pub prompt_cache_epoch: u32,
    /// Database handle for runtime memory/state lookups.
    pub db: crate::db::ChatDb,
    /// Keychain secrets snapshot: injected into the session env file and
    /// listed by name in the terminal runtime context.
    pub secrets: crate::secrets::Secrets,
    /// The rules this session imports, for a session `/import-claude` or
    /// `/import-codex` opened.
    pub rules_import: Option<crate::rules_import::RulesImport>,
    /// The daemon's live limits, shared by every agent it builds.
    pub limits: super::LiveLimits,
    /// Builds a model for an explicit `provider::model` selector, serving
    /// `subagent --model` and `model = "..."` definitions.
    pub subagent_models: Option<crate::subagent::SubagentModelResolver<ProviderLlm>>,
    /// What the `models` command lists.
    pub model_listing: crate::agent::models_tool::ModelListing,
    /// The repo-search handle and PR land locks the daemon shares.
    pub services: crate::terminal_commands::SharedServices,
    /// Daemon-wide sleep state observed by the session's sleep context source.
    pub sleep: Option<Arc<crate::sleep::SleepState>>,
    /// Whether this agent runs as a normal user session or a hidden companion.
    pub session_role: crate::fusion::SessionRole,
    /// Experimental Truman mode configuration when this is a subject main session.
    pub truman_mode: Option<crate::truman::TrumanModeState>,
    /// Optional parent session grants mirrored into a Fusion companion sidekick.
    pub shared_grants: Option<Grants>,
    /// Shared session job registry reused across main-agent rebuilds.
    pub shared_jobs: Option<aither_sandbox::Jobs>,
    /// Shared session `tui` registry reused across main-agent rebuilds.
    pub tui_registry: Option<super::tui_tool::TuiRegistry>,
    /// Reader reporting whether this session currently owns a running managed browser.
    pub live_browser: Option<super::live_resources::AnyBrowserLiveReader>,
    /// Additional live-resource providers included in post-compaction recall and
    /// turn-end unattended checks.
    pub live_resource_providers: Vec<super::live_resources::AnyLiveResourceProvider>,
}

/// Session-scoped inputs for [`MayAgent::from_config_with_model_and_permissions`].
#[derive(Debug)]
pub struct MayAgentSessionInput<'a> {
    /// Session sandbox directory (the shell's working directory).
    pub sandbox_dir: PathBuf,
    /// May directory (`~/.may/`).
    pub may_dir: PathBuf,
    /// Host directory where May was launched.
    pub cwd: PathBuf,
    /// Session ID.
    pub session_id: SessionId,
    /// Channel for workspace access requests.
    pub workspace_request_broker: WorkspaceRequestBroker,
    /// Channel for ask-user requests.
    pub ask_user_broker: AskUserBroker,
    /// Database handle for runtime memory/state lookups.
    pub db: crate::db::ChatDb,
    /// Concrete model identifier selected for this request.
    pub model: &'a str,
    /// The providers a fronting daemon pushed, laid over the configured
    /// ones; empty off a cloud home.
    pub pushed_providers: crate::cloud::access::PushedProviders,
    /// Reasoning effort override, if any.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Prompt-cache epoch of the agent this one replaces; 0 for a first build.
    pub prompt_cache_epoch: u32,
    /// Profile this session belongs to.
    pub profile_id: Option<String>,
    /// Optional permission approver handling interactive approval.
    pub permission_approver: Option<PermissionApprover>,
    /// The daemon's live configuration, when the session has one.
    pub live_config: Option<Arc<arc_swap::ArcSwap<MayConfig>>>,
    /// Discovery and messaging between main agents, when the daemon hosts
    /// the session.
    pub agent_messaging: Option<crate::agent_link::AgentMessaging>,
    /// Optional profile persona overlay injected into the agent context.
    pub profile_persona: Option<String>,
    /// Optional profile memories injected as read-only context.
    pub profile_memories: Option<crate::memory::ProfileMemories>,
    /// Whether reading and saving memories are disabled for the rest of this session.
    pub memory_off: bool,
    /// Whether this session runs non-interactively (no user prompts or `unsafe` approval).
    pub non_interactive: bool,
    /// Session-scoped planning workflow state.
    pub plan_state: SessionPlanState,
    /// Session-scoped execution mode, orthogonal to `plan_state`.
    pub execution_mode: crate::session::ExecutionMode,
    /// Resolved location info, when the profile is location-aware.
    pub location: Option<crate::location::LocationInfo>,
    /// Channel for scheduled-task create requests.
    pub task_broker: Option<crate::agent::task_tool::TaskBroker>,
    /// The session's prompt queue, when the daemon hosts it.
    pub session_prompts: Option<crate::task_wake::SessionPrompts>,
    /// Channel for tunnel registrations.
    pub tunnel_broker: Option<crate::agent::tunnel_tool::TunnelBroker>,
    /// The daemon's ACP hosts; connected ACP agents run on them, inside the
    /// session's sandbox.
    pub acp_host: Option<Arc<super::acp_subagent::AcpHosts>>,
    /// Channel for browser requests.
    pub browser_broker: Option<BrowserBroker>,
    /// Daemon handles for `computer` commands (macOS local only).
    #[cfg(target_os = "macos")]
    pub computer: Option<crate::agent::computer_tool::ComputerHandles>,
    /// Channel for register-skills requests.
    pub register_skills_broker: Option<RegisterBroker>,
    /// Execution environment (local heel sandbox or container).
    pub environment: AgentEnvironment,
    /// Trusted baseline tool distribution used by every configured backend.
    pub tool_distribution: Arc<crate::tools::ToolDistribution>,
    /// Prepared tool environments kept across agent rebuilds.
    pub tool_environments: ToolEnvironmentCache,
    /// The daemon's machine-wide jobserver pool.
    pub job_server: crate::jobserver::JobServer,
    /// Which provider candidate this build should try (retry counter).
    pub provider_attempt: usize,
    /// The session's subagent tracker; `None` starts a fresh one.
    pub subagent_tracker: Option<may_client::subagent_tracker::SubagentTracker>,
    /// The daemon's connectivity source.
    pub connectivity: aither_connectivity::Connectivity,
    /// The rules this session imports, for a session `/import-claude` or
    /// `/import-codex` opened.
    pub rules_import: Option<crate::rules_import::RulesImport>,
    /// The daemon's live limits, shared by every agent it builds.
    pub limits: super::LiveLimits,
    /// The repo-search handle and PR land locks the daemon shares.
    pub services: crate::terminal_commands::SharedServices,
    /// The model's context window as the daemon resolved it (provider
    /// report, then the model table); the agent compacts against it.
    pub model_context_window: Option<u32>,
    /// Daemon-wide sleep state observed before each request.
    pub sleep: Option<Arc<crate::sleep::SleepState>>,
    /// Whether this agent runs as a normal user session or a hidden companion.
    pub session_role: crate::fusion::SessionRole,
    /// Experimental Truman mode configuration when this is a subject main session.
    pub truman_mode: Option<crate::truman::TrumanModeState>,
    /// Optional parent session grants mirrored into a Fusion companion sidekick.
    pub shared_grants: Option<Grants>,
    /// Shared session job registry reused across main-agent rebuilds.
    pub shared_jobs: Option<aither_sandbox::Jobs>,
    /// Shared session `tui` registry reused across main-agent rebuilds.
    pub tui_registry: Option<super::tui_tool::TuiRegistry>,
    /// Reader reporting whether this session currently owns a running managed browser.
    pub live_browser: Option<super::live_resources::AnyBrowserLiveReader>,
    /// Additional live-resource providers included in post-compaction recall and
    /// turn-end unattended checks.
    pub live_resource_providers: Vec<super::live_resources::AnyLiveResourceProvider>,
}

pub type MayAgentInner = Agent<ProviderLlm, MayHooks, ProviderLlm>;

/// The launch-approved authority a delegated worker's execution assembly is
/// gated by: every escalation (`unsafe`, `ssh`, `publish`, `workspace`) goes
/// through `approvals` under the `"delegate"` requester kind, and `grants` is
/// exactly what the launch gate approved — a worker never widens it through
/// files it can write.
pub struct DelegateAuthority {
    /// Owning bot id.
    pub bot_id: String,
    /// This delegated worker's agent id (also its `session_id`).
    pub agent_id: String,
    /// The bot's approval router.
    pub approvals: crate::bot::BotApprovalRouter,
    /// The pause every approval wait of this worker's commands shares.
    pub pause: may_harness::harness::approval_pause::ApprovalPause,
    /// The launch-approved grant set the worker's shell mounts.
    pub grants: aither_sandbox::Grants,
}

/// The prepared execution pieces a delegated worker's agent is built from:
/// the same shell, permissions, tools and command table a session gets, with
/// no session-only registries attached.
pub struct DelegateExecution {
    /// The worker's sandboxed shell.
    pub shell: Arc<SessionShell>,
    /// The toolkit registering the shell's tools on the agent builder.
    pub toolkit: ShellToolkit,
    /// The worker's permission handler: bot-routed gates, no user prompt.
    pub permissions: TerminalPermissionHandler,
    /// Fork source the worker's agent builder must be given.
    pub fork_source: aither_agent::ForkSource,
    /// The worker's subagent run tracker.
    pub subagent_tracker: may_client::subagent_tracker::SubagentTracker,
    /// The rendered command table instruction for the worker's agent.
    pub commands: String,
}

/// Everything [`MayAgent::prepare_execution`] assembles before the session's
/// agent is built: fields are the locals the session build consumes after the
/// shell exists.
#[allow(clippy::struct_excessive_bools)]
struct PreparedExecution {
    session_paths: SessionPaths,
    workspace: MayWorkspace,
    workspace_sync_key: Option<(PathBuf, Option<Vec<u8>>, bool, PathBuf)>,
    skills_dir: PathBuf,
    grants: Grants,
    memories_dir: PathBuf,
    tools: crate::tools::ToolEnvironments,
    refused_reads: crate::command_policy::RefusedReads,
    call_interpreters: super::hooks::CallInterpreters,
    read_epochs: crate::command_policy::FileReadEpochs,
    permissions: TerminalPermissionHandler,
    fusion_pair: Option<Arc<crate::fusion::FusionPairState>>,
    edit_tracker: Option<crate::fusion::WorkspaceEditTracker>,
    edit_bypass_notices: Option<crate::command_policy::EditBypassNotices>,
    budgets: crate::shell::ShellBudgets,
    host_command_notices: crate::command_policy::HostCommandNotices,
    shell: Arc<SessionShell>,
    registry: crate::ipc::CommandRegistry,
    shared_terminal_commands: crate::terminal_commands::SharedTerminalCommands,
    runtime_system_context: RuntimeSystemContext,
    llm: ProviderLlm,
    btw_llm: ModelSlot<ProviderLlm>,
    issue_store: crate::issue::ResolvedIssueStore,
    hook_runtime: Option<Arc<crate::session::SessionRuntimeService>>,
    language_guard: crate::harness::language::LanguageGuard,
    subagent_tracker: may_client::subagent_tracker::SubagentTracker,
    task_events: crate::harness::working_document::WorkEvents,
    toolkit: ShellToolkit,
    cache_lifetime: aither_agent::context::CacheLifetime,
    vision_ocr: crate::vision_ocr::VisionOcr,
    works_in_clone: bool,
    readonly_checkouts: Vec<PathBuf>,
    readonly_checkout: Option<String>,
    remote_repo: Option<String>,
    indexed_search_command: Option<&'static str>,
}

/// The May agent.
pub struct MayAgent {
    inner: MayAgentInner,
    /// The session's shell: its jobs, events and grants.
    shell: Arc<SessionShell>,
    /// The facts the session's shells raise about their jobs, which the idle
    /// agent waits on.
    job_events: super::job_events::SessionJobBridge,
    /// Earlier shells' job registries kept for `pipe` while retained stages
    /// remain within their retention window.
    prior_jobs: super::pipe_tool::PriorJobs,
    /// Session-scoped registry of open `tui` PTY sessions.
    tui_registry: super::tui_tool::TuiRegistry,
    tools: ToolEnvironments,
    environment: AgentEnvironment,
    /// Where a fact of a main-agent job is told to the clients that show it.
    job_facts_tx: async_channel::Sender<JobFact>,
    /// The other end of [`Self::job_facts_tx`].
    job_facts: async_channel::Receiver<JobFact>,
    /// Set when the user stopped the run: facts wait for the user's next
    /// input instead of waking the session.
    interrupted: bool,
    /// Shared sleep state, when hosted by a daemon.
    sleep: Option<Arc<crate::sleep::SleepState>>,
    /// Sleep epoch last observed by the model in this context window (`0` = awake).
    sleep_seen_epoch: Arc<AtomicU64>,
    /// Shared swarm service, when hosted by a daemon.
    swarm: Option<crate::swarm::SwarmService>,
    /// Swarm `(workdir, board_epoch)` last delivered to this warm context.
    swarm_seen: crate::swarm::SwarmSeenState,
    /// The live grants of the session's sandbox: an approved workspace
    /// request reaches the shell through them.
    grants: Grants,
    /// Daemon-held default-branch checkout roots granted read-only to this
    /// session; preserved across workspace grant refreshes.
    readonly_checkouts: Vec<PathBuf>,
    permissions: TerminalPermissionHandler,
    session_id: SessionId,
    may_dir: PathBuf,
    memories_dir: PathBuf,
    skills_dir: PathBuf,
    sandbox_dir: PathBuf,
    provider_id: String,
    model_id: String,
    provider_fingerprint: u64,
    model_context_window: Option<u32>,
    /// The thresholds the agent compacts by; `/context` reports them.
    context_policy: aither_agent::ContextPolicy,
    /// The commands registered by name with their descriptions; the command
    /// table lists them and every tool of the registry's command sets.
    command_descriptions: Vec<(String, String)>,
    core_commands: Vec<crate::terminal_commands::CoreCommandUsage>,
    /// The registry whose command sets (MCP servers) the table reads live.
    commands: CommandRegistry,
    /// The commands registered by name; `/context` counts every other row of
    /// the command table as an MCP tool.
    named_commands: Vec<String>,
    /// The native tool definitions the agent sends with every request;
    /// `/context` sizes them.
    native_tools: Vec<aither_core::llm::tool::ToolDefinition>,
    runtime_system_context: RuntimeSystemContext,
    subagent_tracker: may_client::subagent_tracker::SubagentTracker,
    /// Model clone reserved for `/btw` side questions.
    btw_llm: ModelSlot<ProviderLlm>,
    language_guard: LanguageGuard,
    /// Set when the `compact` tool ended a turn for a compaction.
    compaction_requested: Arc<AtomicBool>,
    /// The loop detection of the agent's runs.
    loops: LoopWatch,
    /// Hands the window's measure to the `compact` valve and the warning.
    watch: RunWatch,
    /// Path of this agent in the run tree, for invalidating unchanged-read stamps.
    agent_path: AgentPath,
    /// Shared per-agent unchanged-read epoch table.
    read_epochs: FileReadEpochs,
    /// Set on freshly built agents so Turn 1 skips redundant disk/tokenizer
    /// re-sync right after `MayAgent::new`.
    runtime_context_fresh: bool,
    /// Last synced `(cwd, workspace.toml raw bytes, memory_off, skills_dir)` so
    /// unchanged warm turns skip redundant `WorkspaceConfig::load` and `git2`
    /// project discovery in `MayWorkspace::new`.
    workspace_sync_key: Option<(PathBuf, Option<Vec<u8>>, bool, PathBuf)>,
    /// Last synced `(secrets.json raw bytes, secret names)` so unchanged warm
    /// turns skip redundant macOS Keychain IPC when rendering `<permissions>`.
    secret_names_cache: Option<(Vec<u8>, Vec<String>)>,
    /// This agent's entry among the daemon's btw fork hosts, while it is the
    /// session's agent.
    _fork_registration: Option<crate::agent_link::ForkRegistration>,
    /// Database handle for Fusion keep-warm wait lookups.
    db: ChatDb,
    /// Live configuration for reading live-configurable Fusion grace windows.
    live_config: Option<Arc<arc_swap::ArcSwap<MayConfig>>>,
    /// Whether this agent is a main user session or a hidden companion.
    session_role: crate::fusion::SessionRole,
    /// Experimental Truman mode state active on this main session, if any.
    truman_mode: Option<crate::truman::TrumanModeState>,
    /// Current live execution mode of this session.
    execution_mode: crate::session::ExecutionMode,
    /// Shared Fusion lead/sidekick pair state when hosted by a daemon.
    fusion_pair: Option<Arc<crate::fusion::FusionPairState>>,
    /// Workspace mutation tracker for lead `terminal` calls in Fusion mode.
    edit_tracker: Option<crate::fusion::WorkspaceEditTracker>,
    /// Parent session grants mirrored into a Fusion companion sidekick across turns.
    shared_grants: Option<Grants>,
    /// Whether outbound network is blocked (restricted network policy).
    network_restricted: bool,
    /// Whether this session runs non-interactively (no user prompts or `unsafe` approval).
    non_interactive: bool,
    /// Description requirement policy this agent's `terminal` tool was built with.
    description_policy: aither_sandbox::DescriptionPolicy,
    /// Issue backend metadata for live `<work>` instruction updates.
    issue_backend: crate::issue::IssueBackendInfo,
    /// Whether this session works in a derived repository clone.
    works_in_clone: bool,
}

/// Effective prompt-cache lifetime for a session: Fusion lead and sidekick use
/// a 1-hour retention window unless the backend's cache is permanent.
const fn effective_cache_lifetime(
    advertised: crate::cache_lifetime::CacheLifetime,
    is_fusion: bool,
) -> crate::cache_lifetime::CacheLifetime {
    if is_fusion && matches!(advertised, crate::cache_lifetime::CacheLifetime::Limited(_)) {
        crate::cache_lifetime::CacheLifetime::Limited(std::time::Duration::from_hours(1))
    } else {
        advertised
    }
}

/// Mirrors the parent session's repository clones and external workspace grants
/// into a companion sidekick while keeping the parent's sandbox scratch files
/// and `$MAY_TASKS` isolated.
fn mirror_parent_grants(grants: &Grants, parent_sandbox: &Path, shared: Option<&Grants>) {
    grants.add_writable(parent_sandbox.join("repos"));
    if let Some(shared) = shared {
        let snapshot = shared.snapshot();
        for path in &snapshot.readable {
            if !path.starts_with(parent_sandbox) {
                grants.add_readable(path);
            }
        }
        for path in &snapshot.writable {
            if !path.starts_with(parent_sandbox) {
                grants.add_writable(path);
            }
        }
    }
}

/// The prompt cache of `session_id`'s agent resumed at `epoch`: the one
/// identity both the agent's requests and its side requests take their key
/// from.
fn session_prompt_cache(session_id: &str, epoch: u32) -> PromptCache {
    PromptCache::new(session_id).with_epoch(epoch)
}

/// `model` for a side request of `session_id`'s agent at prompt-cache
/// `epoch`: its requests carry the key the agent's own take, so the provider
/// places both on the same cache shard.
#[must_use]
pub fn side_slot(
    model: &ModelSlot<ProviderLlm>,
    session_id: &str,
    epoch: u32,
) -> ModelSlot<ProviderLlm> {
    let mut slot = model.clone();
    slot.parameters = slot
        .parameters
        .prompt_cache_key(session_prompt_cache(session_id, epoch).key());
    slot
}

impl std::fmt::Debug for MayAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MayAgent")
            .field("session_id", &self.session_id)
            .field("sandbox_dir", &self.sandbox_dir)
            .field("provider_id", &self.provider_id)
            .field("model_id", &self.model_id)
            .field("model_context_window", &self.model_context_window)
            .finish_non_exhaustive()
    }
}

/// Pre-warms the shared local host [`ToolEnvironments`] slot on daemon startup
/// so the first session does not wait for binary verification or staging.
pub async fn prewarm_host_tools(
    may_dir: &Path,
    tool_distribution: &crate::tools::ToolDistribution,
    tool_environments: &ToolEnvironmentCache,
    edit_mode: may_protocol::edit_mode::EditMode,
) {
    let session_id = SessionId::from_string("__daemon_prewarm__".to_string());
    let tools_dir = crate::session::MayHomePaths::new(may_dir.to_path_buf()).tools_dir();
    match tool_environments
        .acquire(&session_id, HomeBackend::Local, edit_mode)
        .await
    {
        Ok(Acquired::Ready(_)) => {}
        Ok(Acquired::Prepare(lease)) => {
            match ToolEnvironments::prepare_host(tool_distribution, &tools_dir, edit_mode).await {
                Ok(tools) => lease.complete(tools),
                Err(error) => {
                    tracing::warn!(%error, "failed to pre-warm host tool environments");
                }
            }
        }
        Err(error) => {
            tracing::debug!(%error, "skipped host tool environment pre-warm");
        }
    }
}

/// The session's prepared tools: the cached ones when the session's home
/// backend is unchanged, otherwise prepared now.
async fn session_tools(
    config: &MayAgentConfig,
    backend: HomeBackend,
) -> Result<ToolEnvironments, MayAgentError> {
    let started = std::time::Instant::now();
    let tools_dir = crate::session::MayHomePaths::new(config.may_dir.clone()).tools_dir();
    let (tools, outcome) = match config
        .tool_environments
        .acquire(&config.session_id, backend, config.edit_mode)
        .await?
    {
        Acquired::Ready(tools) => (*tools, "adopted"),
        Acquired::Prepare(lease) => {
            let tools = match &config.environment {
                AgentEnvironment::Local => {
                    ToolEnvironments::prepare_host(
                        &config.tool_distribution,
                        &tools_dir,
                        config.edit_mode,
                    )
                    .await
                }
                AgentEnvironment::Container {
                    container_id,
                    container_exec,
                    ..
                } => {
                    ToolEnvironments::prepare_container(
                        container_exec.clone(),
                        container_id,
                        &config.tool_distribution,
                        &tools_dir,
                        config.edit_mode,
                    )
                    .await
                }
            }
            .inspect_err(|error| {
                tracing::error!(
                    stage = "tool_preparation",
                    %error,
                    "tool environment preparation failed"
                );
            })?;
            lease.complete(tools.clone());
            (tools, "prepared")
        }
    };
    tracing::debug!(
        stage = "tool_preparation",
        session_id = %config.session_id,
        outcome,
        elapsed_ms = started.elapsed().as_millis(),
        "session tool environments ready"
    );
    Ok(tools)
}

impl MayAgent {
    /// Create a new `MayAgent`.
    ///
    /// # Errors
    ///
    /// Returns [`MayAgentError`] when the session's environment cannot be
    /// prepared — opening the network audit log, preparing the tools,
    /// building the shell, or registering the skills/subagents directories
    /// fails.
    /// The shared execution assembly — workspace, grants, tools, policies,
    /// permissions, shell and command registry — that a session's [`MayAgent`]
    /// and a delegated worker's agent both build on. `delegate` is `Some` for
    /// a delegated worker: its authority replaces every session-only source
    /// (workspace file, session row, supervising-bot lookup, user prompts).
    ///
    /// # Errors
    /// Returns [`MayAgentError`] when the environment cannot be prepared —
    /// the audit log, tool environments, shell build or command registration.
    async fn prepare_execution(
        config: &MayAgentConfig,
        delegate: Option<&DelegateAuthority>,
    ) -> Result<PreparedExecution, MayAgentError> {
        let is_container = matches!(config.environment, AgentEnvironment::Container { .. });
        let is_delegate = delegate.is_some();

        let session_paths = SessionPaths::new(config.sandbox_dir.clone());

        // Create workspace with permissions (only used for local environment context),
        // off the async executor because `WorkspaceConfig::load` and `MayWorkspace::new`
        // read disk and inspect git repositories.
        let ws_config_path = session_paths.workspace_config();
        let (workspace, initial_ws_bytes) = if is_delegate {
            // A delegated worker's sandbox is writable by the worker: its
            // `workspace.toml` must never shape permissions or project
            // authority, so the workspace starts from the trusted empty
            // default. `cwd` is the launch-approved directory the caller put
            // in the config.
            (
                MayWorkspace::trusted_empty(
                    config.sandbox_dir.clone(),
                    config.cwd.clone(),
                    ws_config_path.clone(),
                ),
                None,
            )
        } else {
            let sandbox_dir = config.sandbox_dir.clone();
            let cwd = config.cwd.clone();
            let ws_path = ws_config_path.clone();
            #[allow(
                clippy::disallowed_methods,
                reason = "synchronous file read runs inside blocking::unblock"
            )]
            let prepared = blocking::unblock(move || {
                let raw = match std::fs::read(&ws_path) {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(error) => Err(error),
                };
                let workspace = MayWorkspace::new(sandbox_dir, cwd, ws_path)?;
                Ok::<_, crate::workspace::WorkspaceConfigError>((workspace, raw.ok()))
            })
            .await?;
            (prepared.0, prepared.1)
        };

        let skills_dir = profile_skills_dir(&config.may_dir, config.profile_id.as_deref());
        let workspace_sync_key = initial_ws_bytes.map(|bytes| {
            (
                config.cwd.clone(),
                bytes,
                config.memory_off,
                skills_dir.clone(),
            )
        });

        // Mount workspace grants into the sandbox: read-only dirs become
        // readable mounts, read-write dirs writable mounts. The launch
        // directory is readable by default — `readable_dirs` carries it — and
        // the sandbox dir is the shell's own working directory, so it needs
        // no grant entry of its own. A delegated worker runs under exactly
        // the grants its launch approved — never grants derived from a file
        // the worker itself can write.
        let grants = delegate.map_or_else(Grants::new, |authority| authority.grants.clone());
        let memories_dir = crate::session::MayHomePaths::new(config.may_dir.clone()).memories_dir();
        let memory_file = crate::session::MayHomePaths::new(config.may_dir.clone()).memory_file();
        let global_agents_path =
            crate::session::MayHomePaths::new(config.may_dir.clone()).global_agents_md();
        let backend = match &config.environment {
            AgentEnvironment::Local => HomeBackend::Local,
            AgentEnvironment::Container {
                container_id,
                container_ipc_route,
                ..
            } => HomeBackend::container(container_id, container_ipc_route),
        };
        let may_config = config
            .live_config
            .as_ref()
            .map_or_else(crate::config::MayConfig::default, |live| {
                (**live.load()).clone()
            });
        let repos_root = config
            .session_role
            .parent_sandbox_dir()
            .unwrap_or(&config.sandbox_dir);
        let repos_session_id = config
            .session_role
            .parent_session_id()
            .unwrap_or(&config.session_id);
        // Delegated workers share every ordinary service but carry no Fusion
        // `sidekick`, swarm, truman or session-approval route: theirs come
        // from their own authority.
        let services = delegate.map_or_else(
            || config.services.clone(),
            |_| config.services.for_delegate(),
        );
        let session_repos = crate::repo_clone::SessionRepos::new(
            repos_root,
            repos_session_id.as_str(),
            config.db.clone(),
        )
        .with_may_config(may_config.clone())
        .with_forge_auth(services.forge_auth.clone())
        .with_checkouts(services.checkouts.clone());

        let (
            (),
            network_audit,
            session_ids,
            tools,
            memory_content,
            repo_clones_res,
            session_row,
            worktree,
            global_agents,
            agents_index,
            skill_registry,
        ) = futures_util::join!(
            async {
                let _ = async_fs::create_dir_all(&memories_dir).await;
                let _ = async_fs::create_dir_all(&config.sandbox_dir).await;
            },
            async {
                aither_sandbox::open_network_audit_log(
                    config.may_dir.join(crate::config::NETWORK_AUDIT_LOG_SUBDIR),
                    crate::config::NETWORK_AUDIT_MAX_FILES,
                )
                .await
                .map_err(|e| MayAgentError::Sandbox(e.to_string()))
            },
            async {
                config
                    .db
                    .session_ids(config.session_id.as_str())
                    .await
                    .map_err(MayAgentError::SessionIds)
            },
            session_tools(config, backend),
            async {
                if config.memory_off {
                    String::new()
                } else {
                    async_fs::read_to_string(&memory_file)
                        .await
                        .unwrap_or_else(|error| {
                            if error.kind() != std::io::ErrorKind::NotFound {
                                tracing::error!(error = %error, "failed to load global memory file");
                            }
                            String::new()
                        })
                }
            },
            session_repos.clones(),
            config.db.get_session(config.session_id.as_str()),
            async {
                let cwd = config.cwd.clone();
                blocking::unblock(move || crate::repo_search::worktree_root(&cwd)).await
            },
            agents_md::load_global(&global_agents_path),
            agents_md::discover(&config.cwd),
            load_skill_registry(&skills_dir),
        );
        let network_audit = network_audit?;
        let session_ids = session_ids?;
        let tools = tools?;
        let catalog = tools.catalog().clone();

        let is_truman_simulator = config.session_role.is_truman_simulator();
        if !is_truman_simulator && !is_delegate {
            sync_grants_with_workspace(
                &grants,
                &workspace,
                &config.sandbox_dir,
                (!config.memory_off).then_some(memories_dir.as_path()),
                &skills_dir,
                &[],
            );
            if let Some(parent_sandbox) = config.session_role.parent_sandbox_dir() {
                mirror_parent_grants(&grants, parent_sandbox, config.shared_grants.as_ref());
            }
        }

        let call_interpreters = super::hooks::CallInterpreters::default();
        // Every wait on the user holds the same pause: a command's own
        // timeout never counts the time it waited on an answer.
        let approval_pause = delegate.map_or_else(
            crate::harness::approval_pause::ApprovalPause::new,
            |authority| authority.pause.clone(),
        );
        // Every derived approver clone shares the call→interpreter record.
        let permission_approver = config.permission_approver.clone().map(|approver| {
            approver
                .with_interpreters(call_interpreters.clone())
                .with_approval_pause(approval_pause.clone())
        });
        // Subagent escalations are decided by the agent that launched them
        // before they reach the user: one registry shared by the handler and
        // the `subagent` command.
        // A delegate has no user to fall back to: the approver and live
        // config its gates share must be present rather than defaulted.
        if delegate.is_some()
            && (config.permission_approver.is_none() || config.live_config.is_none())
        {
            return Err(MayAgentError::Delegate(
                "a delegated worker requires a permission approver and the daemon's live config"
                    .to_string(),
            ));
        }
        // The delegate's `unsafe`, `ssh`, `workspace` and publish gates all
        // record under one route.
        let delegate_route = delegate.map(|authority| {
            (
                super::publish_approval::BotPublishRoute {
                    router: authority.approvals.clone(),
                    bot_id: authority.bot_id.clone(),
                    requester_kind: "delegate".to_string(),
                    requester_id: authority.agent_id.clone(),
                },
                authority.pause.clone(),
            )
        });
        let mut child_approvals = crate::subagent::ChildApprovals::new();
        if let Some(prompts) = &config.session_prompts {
            child_approvals = child_approvals
                .with_session(prompts.clone(), config.session_id.as_str().to_string());
        }
        let supervising_bot = match delegate {
            Some(authority) => Some(authority.bot_id.clone()),
            None => config
                .db
                .supervising_bot_for_session(config.session_id.as_str())
                .await
                .ok()
                .flatten(),
        };
        let mut permissions = TerminalPermissionHandler::for_agent(
            permission_approver.clone(),
            config.network_policy.clone(),
            config.profile_id.clone(),
        )
        .with_non_interactive(config.non_interactive)
        .with_child_approvals(child_approvals.clone());
        if !is_delegate {
            permissions = permissions.with_ssh_authorizer(
                super::ssh_authorizer::MaySshAuthorizer::new_with_pause(
                    config.session_id.as_str().to_string(),
                    config.ask_user_broker.clone(),
                    config.db.clone(),
                    approval_pause.clone(),
                ),
            );
        }
        if let Some((route, pause)) = &delegate_route {
            permissions = permissions.with_bot_route(route.clone(), pause.clone());
        } else if let (Some(bot_id), Some(bot_router)) =
            (supervising_bot.as_ref(), services.bot_approvals())
        {
            permissions = permissions.with_bot_route(
                super::publish_approval::BotPublishRoute {
                    router: bot_router,
                    bot_id: bot_id.clone(),
                    requester_kind: "session".to_string(),
                    requester_id: config.session_id.as_str().to_string(),
                },
                approval_pause.clone(),
            );
        }
        if is_truman_simulator {
            permissions = permissions.for_read_only_subagent();
        }
        // Local and container commands draw from the pool: a container
        // command's fifo is made in the container's kernel and brokered by
        // aither's relay over its exec, so it works on VM-backed runtimes
        // too. A command located on an SSH server runs on another machine,
        // outside the pool, and takes no local token; aither enforces that,
        // so a session with SSH servers is built with the pool like any other.
        let pool = config
            .job_server
            .connect()
            .map_err(|e| MayAgentError::Sandbox(e.to_string()))?;
        let ssh_servers: Vec<SshServer> = if is_truman_simulator {
            Vec::new()
        } else {
            config
                .ssh_servers
                .iter()
                .map(|s| SshServer {
                    name: s.name.clone(),
                    target: s.target.clone(),
                })
                .collect()
        };
        // The session's runtime service owns one refused-read record so the
        // UI can tell a refused read from a failed call.
        let refused_reads = config
            .permission_approver
            .as_ref()
            .and_then(|approver| approver.runtime_service.clone())
            .map_or_else(crate::command_policy::RefusedReads::default, |runtime| {
                runtime.refused_reads()
            });
        let read_epochs = FileReadEpochs::default();
        let fusion_pair = services
            .fusion()
            .and_then(|fusion| match &config.session_role {
                crate::fusion::SessionRole::Main => {
                    Some(fusion.pairs().for_parent(config.session_id.as_str()))
                }
                crate::fusion::SessionRole::FusionSidekick {
                    parent_session_id, ..
                } => Some(
                    fusion
                        .pairs()
                        .link_companion(parent_session_id.as_str(), config.session_id.as_str()),
                ),
                crate::fusion::SessionRole::TrumanSimulator { .. } => None,
            });
        let (write_lease, edit_tracker) = if config.session_role.is_sidekick() || is_delegate {
            (None, None)
        } else {
            let tasks_path = session_paths.tasks_path();
            let (lease, tracker) = if let Some(pair) = &fusion_pair {
                pair.set_execution_mode(config.execution_mode.clone());
                let lease = pair.write_lease(&config.sandbox_dir, &tasks_path);
                let tracker = pair.edit_tracker(config.sandbox_dir.clone(), tasks_path);
                (lease, tracker)
            } else {
                let lease = crate::command_policy::WorkspaceWriteLease::new(
                    &config.sandbox_dir,
                    &tasks_path,
                );
                let tracker = crate::fusion::WorkspaceEditTracker::new(
                    config.sandbox_dir.clone(),
                    tasks_path,
                    lease.clone(),
                    config.execution_mode.is_fusion(),
                );
                (lease, tracker)
            };
            let extra_roots = workspace
                .writable_dirs()
                .into_iter()
                .cloned()
                .collect::<Vec<_>>();
            tracker.set_extra_roots(extra_roots);
            (Some(lease), Some(tracker))
        };
        let budgets = {
            let scoped = config.limits.shell().scoped();
            if config.non_interactive {
                scoped.with_foreground_wait_scale(NON_INTERACTIVE_FOREGROUND_WAIT_SCALE)
            } else {
                scoped
            }
        };
        let host_command_notices = HostCommandNotices::default();
        let edit_bypass_notices = config.edit_mode.enforces_hashline_only().then(|| {
            EditBypassNotices::with_sandbox_dir(&config.sandbox_dir).with_grants(grants.clone())
        });
        let assembly = ShellAssembly {
            tools: tools.clone(),
            container: match &config.environment {
                AgentEnvironment::Local => None,
                AgentEnvironment::Container {
                    container_id,
                    container_ipc_route,
                    container_exec,
                    ..
                } => Some(
                    ContainerShellRuntime::new(
                        container_id.clone(),
                        container_ipc_route.clone(),
                        container_exec.clone(),
                    )
                    .with_workspace_mount(
                        crate::container::lifecycle::workspace_mount(&config.sandbox_dir),
                    ),
                ),
            },
            working_dir: config.sandbox_dir.clone(),
            grants: grants.clone(),
            priority: config.command_priority.process_priority(),
            audit_log: network_audit,
            permissions: permissions.clone(),
            // Keychain secrets (`/secret`) land as env vars in every spawned
            // command; the store is re-read per call, so additions take
            // effect without rebuilding the agent. `MAY_TASKS` names the
            // session's `tasks.md` as the commands see it: a container mounts
            // the sandbox directory as its workspace.
            env_source: Some(super::command_env::CommandEnv::new(
                crate::secrets::SessionEnv::new(
                    crate::secrets::SecretStore::new(&config.may_dir),
                    config.session_id.as_str(),
                ),
                if is_container {
                    crate::container::lifecycle::container_workspace_path(crate::tasks_md::FILE)
                } else {
                    session_paths.tasks_path().display().to_string()
                },
            )),
            budgets: budgets.clone(),
            interpreters: vec![Interpreter::Shell, Interpreter::Python],
            policies: PolicySet {
                managed_bash: crate::command_policy::runs_managed_bash(is_container),
                refused: refused_reads.clone(),
                host_command_notices: host_command_notices.clone(),
                read_epochs: read_epochs.clone(),
                checkout_reads: (!is_delegate).then(|| {
                    crate::command_policy::CheckoutReadTracker {
                        checkouts: crate::command_policy::AnyCheckoutRegistry::new(
                            services.checkouts.clone(),
                        ),
                        db: crate::command_policy::AnyCheckoutReadStore::new(config.db.clone()),
                        session_id: config.session_id.as_str().to_string(),
                    }
                }),
                write_lease,
                edit_mode: config.edit_mode,
                edit_bypass_notices: edit_bypass_notices.clone(),
            },
            slot: ShellSlot::new(),
            ssh_servers,
            ids: Some(session_ids.allocator().clone()),
            // A subagent launched from inside a session clone works in a
            // child clone of it.
            spaces: {
                let spaces = super::subagent_spaces::SessionSubagentSpaces::new(
                    crate::repo_clone::SessionRepos::new(
                        &config.sandbox_dir,
                        config.session_id.as_str(),
                        config.db.clone(),
                    )
                    .with_host(crate::host_git::HostGit::inherit())
                    .with_signer_roots(services.signer_roots.clone()),
                );
                // A container's subagent names its working directory by the
                // container path the agent sees, not a host path.
                if is_container {
                    spaces.for_container()
                } else {
                    spaces
                }
            },
            pool: Some(pool),
            connectivity: Some(config.connectivity.clone()),
            jobs: config.shared_jobs.clone(),
            description_policy: config.description_policy,
        };
        let (sandbox, shared_terminal_commands_res) = futures_util::join!(
            assembly.sandbox(),
            async {
                let mut commands = CommandRegistryBuilder::new();
                commands.with_approval_pause(approval_pause.clone());
                let acp = match config.acp.as_ref() {
                    Some(hosts) if !is_container => Some(
                        hosts.agents(
                            config.session_id.as_str(),
                            super::acp_sandbox::SessionServices::new(
                                permission_approver.clone(),
                                config
                                    .job_server
                                    .broker()
                                    .map_err(|e| MayAgentError::Sandbox(e.to_string()))?,
                            ),
                        ),
                    ),
                    Some(_) => {
                        tracing::warn!(
                            "connected ACP agents are not offered in container sessions: they would run on the host"
                        );
                        None
                    }
                    None => None,
                };

                let harness = build_harness();
                let evidence = build_evidence();
                let environment_block = build_environment(
                    &config.model_id,
                    &config.environment,
                    aither_models::lookup(config.model_id.as_str()),
                    config.ssh_servers.clone(),
                    config.non_interactive,
                );
                let terminal = build_terminal(&config.environment, config.edit_mode);
                let permissions_block = build_permissions(
                    &config.environment,
                    config.non_interactive,
                    config.secrets.names(),
                    config.network_policy.as_ref(),
                );
                let time = build_time(
                    &config.request_parameters,
                    &config.timezone,
                    config.location.as_ref(),
                );
                let prepared_tools = build_prepared_tools(&catalog, config.edit_mode)?;
                let subagent_instructions =
                    build_subagent_instructions(SubagentInstructionsInput {
                        environment: &config.environment,
                        non_interactive: config.non_interactive,
                        remote_hosts: config.ssh_servers.clone(),
                        edit_mode: config.edit_mode,
                        prepared_tools: Some(prepared_tools.clone()),
                        secret_names: config.secrets.names(),
                        network_policy: config.network_policy.as_ref(),
                        request_parameters: &config.request_parameters,
                    });
                let mut runtime_system_context =
                    RuntimeSystemContext::new(memory_file, memory_content)
                        .with_memory_enabled(!config.memory_off)
                        .with_instruction(tag::IDENTITY, build_identity(config.non_interactive))
                        .with_instruction(tag::ENVIRONMENT, environment_block)
                        .with_instruction(tag::TERMINAL, terminal)
                        .with_instruction(tag::PREPARED_TOOLS, prepared_tools)
                        .with_instruction(tag::PERMISSIONS, permissions_block)
                        .with_instruction(tag::HARNESS, harness)
                        .with_instruction(tag::EVIDENCE, evidence)
                        .with_instruction(tag::TIME, time);
                if let Some(languages) = build_languages(&config.languages) {
                    runtime_system_context =
                        runtime_system_context.with_instruction(tag::LANGUAGES, languages);
                }

                let repo_clones: Vec<RepoCloneEntry> = repo_clones_res
                    .unwrap_or_default()
                    .into_iter()
                    .map(|record| RepoCloneEntry {
                        clone_path: session_repos.path(&record.dir),
                        source: record.source,
                    })
                    .collect();
                let binding = session_row?
                    .and_then(|row| row.repo)
                    .map(|stored| crate::session::RepoBinding::parse(&stored))
                    .transpose()?;
                let clone_source: Option<
                    Result<
                        Option<crate::repo_clone::CloneSource>,
                        crate::repo_clone::RepoCloneError,
                    >,
                > = if is_delegate {
                    // A worker's checkout authority is launch-time only: no
                    // clone sources are derived inside its writable sandbox.
                    None
                } else if binding.is_none() {
                    if let Some(worktree) = worktree.clone() {
                        let ws_cfg = workspace.config.clone();
                        let may_cfg = may_config.clone();
                        Some(
                            blocking::unblock(move || {
                                crate::repo_clone::CloneSource::of(&worktree, &ws_cfg, &may_cfg)
                            })
                            .await,
                        )
                    } else {
                        None
                    }
                } else {
                    None
                };
                let forge_target = match (&binding, &clone_source) {
                    (Some(crate::session::RepoBinding::Forge(repo)), _) => {
                        let cfg = workspace.config.clone();
                        let (repo, may_cfg) = (repo.clone(), may_config.clone());
                        let key = repo.cache_key();
                        let url = repo.https_clone_url();
                        let publishes = blocking::unblock(move || {
                            crate::trust::effective_for_forge(&cfg, &repo, &may_cfg)
                        })
                        .await
                        .publishes_to_forge();
                        publishes.then_some((key, url))
                    }
                    (
                        None,
                        Some(Ok(Some(crate::repo_clone::CloneSource::Remote { url, repo }))),
                    ) => Some((repo.cache_key(), url.clone())),
                    (None, Some(Ok(_)) | None)
                    | (Some(crate::session::RepoBinding::Local(_)), _) => None,
                    (None, Some(Err(error))) => {
                        tracing::warn!(%error, "failed to resolve repository clone source");
                        None
                    }
                };
                let mut readonly_checkouts = Vec::new();
                let mut readonly_checkout = None;
                let mut clones_work = match (&binding, &clone_source) {
                    (Some(crate::session::RepoBinding::Local(id)), _) => {
                        let cfg = workspace.config.clone();
                        let id = id.clone();
                        let checkout = binding
                            .as_ref()
                            .and_then(crate::session::RepoBinding::checkout)
                            .as_deref()
                            .map(Path::to_path_buf);
                        checkout
                            .map_or_else(
                                || blocking::unblock(|| crate::trust::TrustLevel::LocalBranch),
                                |_| {
                                    let cfg = cfg.clone();
                                    let id = id.clone();
                                    blocking::unblock(move || {
                                        crate::trust::effective_for(&cfg, &id)
                                    })
                                },
                            )
                            .await
                            .clones_work()
                    }
                    (Some(crate::session::RepoBinding::Forge(_)), _) => forge_target.is_some(),
                    (None, Some(Ok(Some(_)))) => true,
                    (None, _) => false,
                };
                if let Some((repo_key, remote_url)) = forge_target {
                    clones_work = true;
                    match config
                        .services
                        .checkouts
                        .current_snapshot_if_present(&repo_key)
                        .await
                    {
                        Ok(Some(snapshot)) => {
                            grants.add_readable(&snapshot.root_dir);
                            readonly_checkouts.push(snapshot.root_dir);
                            if let Err(error) = config
                                .db
                                .seed_seen_checkout_commit(
                                    config.session_id.as_str(),
                                    &repo_key,
                                    &snapshot.head_sha,
                                )
                                .await
                            {
                                tracing::warn!(
                                    session_id = %config.session_id,
                                    repo = %repo_key,
                                    %error,
                                    "failed to record initial checkout commit"
                                );
                            }
                            if !is_container {
                                readonly_checkout =
                                    Some(snapshot.current_dir.display().to_string());
                            }
                        }
                        Ok(None) => {
                            let repo_dir = services.checkouts.repo_dir(&repo_key);
                            grants.add_readable(&repo_dir);
                            readonly_checkouts.push(repo_dir);
                            let checkouts = services.checkouts.clone();
                            let db = config.db.clone();
                            let session_id = config.session_id.as_str().to_string();
                            executor_core::Executor::spawn(
                                &DefaultExecutor,
                                async move {
                                    match checkouts.ensure_present(&repo_key, &remote_url).await {
                                        Ok(snapshot) => {
                                            if let Err(error) = db
                                                .seed_seen_checkout_commit(
                                                    &session_id,
                                                    &repo_key,
                                                    &snapshot.head_sha,
                                                )
                                                .await
                                            {
                                                tracing::warn!(
                                                    %session_id,
                                                    repo = %repo_key,
                                                    %error,
                                                    "failed to record background checkout commit"
                                                );
                                            }
                                        }
                                        Err(error) => {
                                            tracing::warn!(
                                                repo = %repo_key,
                                                %error,
                                                "failed to prepare daemon default-branch checkout in background"
                                            );
                                        }
                                    }
                                },
                            )
                            .detach();
                        }
                        Err(error) => {
                            tracing::warn!(
                                repo = %repo_key,
                                %error,
                                "failed to inspect daemon default-branch checkout"
                            );
                        }
                    }
                }
                let remote_repo = match (&binding, &clone_source) {
                    (Some(crate::session::RepoBinding::Forge(repo)), _)
                    | (None, Some(Ok(Some(crate::repo_clone::CloneSource::Remote { repo, .. })))) => {
                        Some(repo.host_and_path())
                    }
                    _ => None,
                };
                let works_in_clone = !repo_clones.is_empty() || clones_work;
                if let Some(repo_clones) = build_repo_clones_context(
                    &repo_clones,
                    &config.environment,
                    &session_paths,
                    config.non_interactive,
                ) {
                    runtime_system_context =
                        runtime_system_context.with_instruction(tag::REPO_CLONES, repo_clones);
                }

                let agents_label = (!is_container).then(|| config.cwd.display().to_string());
                runtime_system_context = runtime_system_context
                    .with_global_agents_source(global_agents_path)
                    .with_agents_source(config.cwd.clone(), agents_label.as_deref());
                let agents_blocks = build_agents_md_blocks(
                    global_agents.as_ref(),
                    &agents_index,
                    runtime_system_context.agents_root_source(),
                    &[],
                );
                runtime_system_context = runtime_system_context.with_agents_md(agents_blocks);

                let llm = config.llm.clone();
                let terminal_command_llm = llm.clone();
                let btw_llm = ModelSlot::new(llm.clone(), config.request_parameters.clone());
                let ask_flagship = config.ask_models.flagship.clone();
                let ask_balanced = config.ask_models.balanced.clone();
                let ask_fast = config.ask_models.fast.clone();

                // For a delegated worker the per-project workspace file is
                // the bot-owned one (absent => defaults): the file inside its
                // writable sandbox is never trusted.
                let issue_ws_config = delegate.map_or_else(
                    || session_paths.workspace_config(),
                    |authority| {
                        crate::session::MayHomePaths::new(config.may_dir.clone())
                            .bot_paths(&authority.bot_id)
                            .root()
                            .join("workspace.toml")
                    },
                );
                let issue_store = crate::issue::resolve_bound_issue_store(
                    binding.as_ref(),
                    &config.cwd,
                    &issue_ws_config,
                    &may_config,
                    &services.forge_auth,
                    config.db.clone(),
                )?;
                let mut publish_gate = config
                    .live_config
                    .clone()
                    .zip(permission_approver.clone())
                    .map(|(live, approver)| {
                        super::publish_approval::PublishGate::new(live, approver)
                    });
                if let Some((route, _)) = &delegate_route {
                    publish_gate = publish_gate.map(|gate| gate.with_bot_route(route.clone()));
                } else if let (Some(bot_id), Some(bot_router)) =
                    (supervising_bot.as_ref(), services.bot_approvals())
                {
                    publish_gate = publish_gate.map(|gate| {
                        gate.with_bot_route(super::publish_approval::BotPublishRoute {
                            router: bot_router,
                            bot_id: bot_id.clone(),
                            requester_kind: "session".to_string(),
                            requester_id: config.session_id.as_str().to_string(),
                        })
                    });
                }
                let network_restricted = config.network_policy.as_ref().is_some_and(|policy| {
                    policy.mode() == crate::network_policy::NetworkPolicyMode::Restricted
                });
                let imagine_config =
                    config
                        .image_generator
                        .clone()
                        .map(|generator| ImagineCommandConfig {
                            generator: Some(generator),
                            artifacts_dir: session_paths.artifacts_dir(),
                        });
                let agent_messaging = (!config.non_interactive)
                    .then(|| config.agent_messaging.clone())
                    .flatten();
                let task_broker = (!config.non_interactive)
                    .then(|| config.task_broker.clone())
                    .flatten();
                let tunnel_broker = (!config.non_interactive)
                    .then(|| config.tunnel_broker.clone())
                    .flatten();
                let register_skills_broker = (!config.non_interactive)
                    .then(|| config.register_skills_broker.clone())
                    .flatten();
                let hook_runtime = permission_approver
                    .as_ref()
                    .and_then(|approver| approver.runtime_service.clone());
                // A delegated worker never interrupts the user itself: its
                // open questions go through the bot approval route instead.
                let ask_user_runtime = if is_delegate {
                    None
                } else {
                    hook_runtime.clone()
                };

                let language_guard = LanguageGuard::new(config.languages);
                let subagent_tracker = config.subagent_tracker.clone().unwrap_or_default();
                let task_events = hook_runtime
                    .as_ref()
                    .map_or_else(WorkEvents::new, |runtime| {
                        runtime.task_events(config.session_id.as_str())
                    });
                let mut toolkit = ShellToolkit::of(&budgets, config.description_policy)
                    .with_skill_registry(skill_registry)
                    .with_read_epochs(read_epochs.clone());
                if let Some(truman) = config.truman_mode.as_ref()
                    && let Some(truman_service) = services.truman()
                {
                    toolkit = toolkit.with_truman_proxy(crate::truman::TrumanProxyBinding {
                        service: truman_service,
                        session_id: config.session_id.as_str().to_string(),
                        truman: truman.clone(),
                    });
                }
                let cache_lifetime: aither_agent::context::CacheLifetime =
                    config.cache_lifetime.into();
                let keep_alive = matches!(
                    config.cache_lifetime,
                    crate::cache_lifetime::CacheLifetime::Limited(_)
                )
                .then_some(KeepAlive {
                    frequent_idle_threshold: FREQUENT_IDLE_THRESHOLD,
                });

                let vision_ocr = crate::vision_ocr::VisionOcr::new();
                let shared_terminal_commands = Box::pin(register_shared_terminal_commands(
                    &mut commands,
                    SharedTerminalCommandConfig {
                        llm: terminal_command_llm,
                        subagent_tracker: subagent_tracker.clone(),
                        child_approvals: child_approvals.clone(),
                        ask_flagship,
                        ask_balanced,
                        ask_fast,
                        session_id: config.session_id.as_str().to_string(),
                        may_dir: config.may_dir.clone(),
                        sandbox_dir: config.sandbox_dir.clone(),
                        cwd: config.cwd.clone(),
                        db: config.db.clone(),
                        ask_user: ask_user_runtime.clone(),
                        imagine: imagine_config,
                        task_runtime: match &config.environment {
                            AgentEnvironment::Container { .. } => TaskRuntimeKind::Container,
                            AgentEnvironment::Local => TaskRuntimeKind::Local,
                        },
                        task_broker,
                        tunnel_broker,
                        browser_broker: config.browser_broker.clone(),
                        register_skills_broker,
                        request_parameters: config.request_parameters.clone(),
                        workspace_request_broker: (!is_container)
                            .then_some(config.workspace_request_broker.clone()),
                        subagents: SubagentAssembly {
                            toolkit: toolkit.clone(),
                            cache_lifetime,
                            keep_alive,
                            instructions: subagent_instructions,
                            vision_ocr: crate::vision_ocr::VisionOcr::new(),
                            permissions: permissions.clone(),
                            edit_bypass_notices: edit_bypass_notices.clone(),
                        },
                        issue_store: issue_store.clone(),
                        task_events: task_events.clone(),
                        publish_gate,
                        live_config: config.live_config.clone(),
                        workspace_config: workspace.config.clone(),
                        agent_messaging,
                        languages: Some(language_guard.clone()),
                        acp,
                        session_prompts: config.session_prompts.clone(),
                        git: crate::host_git::HostGit::inherit(),
                        timeout_cap: budgets.limits().timeout_cap,
                        tasks_line_limit: config.limits.tasks_lines(),
                        #[cfg(target_os = "macos")]
                        computer: config.computer.clone(),
                        rules_import: config.rules_import.clone(),
                        subagent_models: config.subagent_models.clone(),
                        model_listing: Some(config.model_listing.clone()),
                        services: services.clone(),
                        session_role: config.session_role.clone(),
                        tui_registry: config.tui_registry.clone(),
                        non_interactive: config.non_interactive,
                        network_restricted,
                    },
                ))
                .await?;
                let indexed_search_command = if let Some(ref wt) = worktree
                    && services.repo_search.worktree_index_ready(wt).await
                {
                    Some(if config.edit_mode.uses_hashline() {
                        "rag"
                    } else {
                        "search"
                    })
                } else {
                    None
                };
                Ok::<_, MayAgentError>((
                    commands,
                    shared_terminal_commands,
                    runtime_system_context,
                    llm,
                    btw_llm,
                    issue_store,
                    hook_runtime,
                    language_guard,
                    subagent_tracker,
                    task_events,
                    toolkit,
                    cache_lifetime,
                    vision_ocr,
                    works_in_clone,
                    readonly_checkouts,
                    readonly_checkout,
                    remote_repo,
                    indexed_search_command,
                ))
            }
        );
        let sandbox = sandbox?;
        let (
            commands,
            shared_terminal_commands,
            runtime_system_context,
            llm,
            btw_llm,
            issue_store,
            hook_runtime,
            language_guard,
            subagent_tracker,
            task_events,
            toolkit,
            cache_lifetime,
            vision_ocr,
            works_in_clone,
            readonly_checkouts,
            readonly_checkout,
            remote_repo,
            indexed_search_command,
        ) = shared_terminal_commands_res?;
        let registry = if is_truman_simulator {
            CommandRegistryBuilder::new().build()
        } else {
            commands.build()
        };
        shared_terminal_commands
            .registry_slot
            .bind(registry.clone());
        let shell = assembly.build_on(sandbox, registry.clone()).await?;
        if let Some(pair) = &fusion_pair {
            if config.session_role.is_sidekick() {
                pair.set_sidekick_jobs(shell.jobs());
            } else {
                pair.set_lead_jobs(shell.jobs());
            }
        }
        // A side request forks the agent before it has run any bound command.
        shared_terminal_commands
            .fork_launcher
            .set_with_registry(&shell, registry.clone());
        Ok(PreparedExecution {
            session_paths,
            workspace,
            workspace_sync_key,
            skills_dir,
            grants,
            memories_dir,
            tools,
            refused_reads,
            call_interpreters,
            read_epochs,
            permissions,
            fusion_pair,
            edit_tracker,
            edit_bypass_notices,
            budgets,
            host_command_notices,
            shell,
            registry,
            shared_terminal_commands,
            runtime_system_context,
            llm,
            btw_llm,
            issue_store,
            hook_runtime,
            language_guard,
            subagent_tracker,
            task_events,
            toolkit,
            cache_lifetime,
            vision_ocr,
            works_in_clone,
            readonly_checkouts,
            readonly_checkout,
            remote_repo,
            indexed_search_command,
        })
    }

    /// Builds a session agent from `config`: the full session tool surface
    /// with the session's own permission handler and prompt brokers.
    ///
    /// # Errors
    /// Returns [`MayAgentError`] on the preparation failures of the shared
    /// execution assembly.
    pub async fn new(config: MayAgentConfig) -> Result<Self, MayAgentError> {
        let is_container = matches!(config.environment, AgentEnvironment::Container { .. });
        let is_truman_simulator = config.session_role.is_truman_simulator();
        let PreparedExecution {
            session_paths,
            workspace,
            workspace_sync_key,
            skills_dir,
            grants,
            memories_dir,
            tools,
            refused_reads,
            call_interpreters,
            read_epochs,
            permissions,
            fusion_pair,
            edit_tracker,
            edit_bypass_notices,
            budgets,
            host_command_notices,
            shell,
            registry,
            shared_terminal_commands,
            mut runtime_system_context,
            llm,
            btw_llm,
            issue_store,
            hook_runtime,
            language_guard,
            subagent_tracker,
            task_events,
            toolkit,
            cache_lifetime,
            vision_ocr,
            works_in_clone,
            readonly_checkouts,
            readonly_checkout,
            remote_repo,
            indexed_search_command,
        } = Self::prepare_execution(&config, None).await?;

        // The command table, the capabilities and the efficiency rules are
        // rendered from the commands registered above.
        let prior_jobs = shared_terminal_commands.prior_jobs.clone();
        let tui_registry = shared_terminal_commands.tui_registry.clone();
        let command_descriptions = shared_terminal_commands.descriptions.clone();
        let core_commands = shared_terminal_commands.usages.clone();
        let network_restricted = config.network_policy.as_ref().is_some_and(|policy| {
            policy.mode() == crate::network_policy::NetworkPolicyMode::Restricted
        });
        let capabilities = build_capabilities(
            &command_descriptions,
            &core_commands,
            &config.request_parameters,
            &skills_dir,
            network_restricted,
            config.truman_mode.is_some(),
        )
        .await?;
        let issue_backend = crate::issue::IssueStore::info(&issue_store);
        runtime_system_context = runtime_system_context
            .with_instruction(tag::EFFICIENCY, build_efficiency(config.edit_mode))
            .with_instruction(tag::EDITING, build_editing(config.edit_mode))
            .with_instruction(tag::CAPABILITIES, capabilities)
            .with_instruction(
                tag::COMMANDS,
                build_commands(&command_descriptions, registry.command_sets()),
            )
            .with_instruction(
                tag::WORK,
                build_work(
                    &issue_backend,
                    works_in_clone,
                    !config.memory_off,
                    config.non_interactive,
                ),
            )
            .with_instruction(
                tag::SESSION,
                build_session(
                    &config.environment,
                    &session_paths,
                    (!is_container).then(|| config.cwd.display().to_string()),
                    readonly_checkout,
                    remote_repo.as_deref(),
                    &issue_backend,
                    indexed_search_command,
                ),
            );

        // Another agent's `btw` forks this agent from the requests it
        // publishes, whether it is working or idle.
        let fork_registration = config.agent_messaging.as_ref().map(|messaging| {
            messaging.forks.register(
                config.session_id.as_str(),
                shared_terminal_commands.fork_source.clone(),
                btw_llm.clone(),
                shared_terminal_commands.fork_launcher.clone(),
                toolkit.clone(),
                config.languages,
                permissions.for_read_only_subagent(),
                crate::secrets::SecretRedactor::for_session(
                    &config.may_dir,
                    config.session_id.as_str(),
                ),
            )
        });

        let (mut runtime_system_context, browser_blocks) =
            apply_runtime_context(runtime_system_context, &config, &workspace);
        runtime_system_context = if let Some(truman_prompt) = config.session_role.truman_prompt() {
            RuntimeSystemContext::new(
                crate::session::MayHomePaths::new(config.may_dir.clone()).memory_file(),
                String::new(),
            )
            .with_memory_enabled(false)
            .with_instruction(
                tag::IDENTITY,
                crate::truman::build_truman_simulator_prompt(truman_prompt),
            )
            .with_instruction(
                tag::TIME,
                build_time(
                    &config.request_parameters,
                    &config.timezone,
                    config.location.as_ref(),
                ),
            )
        } else {
            runtime_system_context.with_instruction(tag::BROWSER, browser_blocks)
        };

        let valve = Arc::new(CompactSignal::with_floor(
            config.context_policy.compaction_floor,
        ));
        let compaction_requested = Arc::new(AtomicBool::new(false));
        let loops = LoopWatch::new(config.limits.loops());
        let hooks = MayHooks {
            runtime: hook_runtime.clone(),
            session_id: config.session_id.clone(),
            redactor: SecretRedactor::for_session(&config.may_dir, config.session_id.as_str()),
            refused: refused_reads,
            interpreters: call_interpreters,
            jobs: shell.jobs(),
            valve: valve.clone(),
            compaction: compaction_requested.clone(),
            loops: loops.clone(),
            vision_ocr,
            call_images: registry.call_images(),
            outputs_dir: shell.output_store().dir().to_path_buf(),
            kept: super::hooks::KeptCalls::new(registry.kept_receiver()),
            edit_tracker: edit_tracker.clone(),
        };
        let effective_max_iterations = if config.max_iterations == 0 {
            usize::MAX
        } else {
            config.max_iterations
        };
        let watch_host_load = config.truman_mode.is_none() && !is_truman_simulator;
        let host_load_sources = watch_host_load.then(|| {
            let clock = config
                .clock
                .clone()
                .map_or_else(AnyClock::default, AnyClock::new);
            let reader = config.host_reader.as_ref().map_or_else(
                || {
                    SystemReader::new().map_or_else(
                        |error| {
                            tracing::warn!(
                                %error,
                                "this host's load cannot be read; it is not watched"
                            );
                            AnyHostReader::new(UnwatchedHost)
                        },
                        AnyHostReader::new,
                    )
                },
                HostReaderSource::reader,
            );
            let monitor = HostLoadMonitor::new(
                reader,
                config.host_load.clone(),
                budgets.limits().foreground_wait,
            )
            .with_disk(
                config.limits.disk(),
                home_volumes(
                    AnyDiskReader::new(SystemDisk::new(&config.sandbox_dir)),
                    shell.container_probe(),
                ),
            );
            crate::harness::host_load::spawn(
                &DefaultExecutor,
                monitor,
                Some(RunawayGuard::new(shell.job_memory())),
                clock,
            )
            .into_sources()
        });

        let (job_facts_tx, job_facts) = async_channel::unbounded();
        let gauge = Arc::new(WindowGauge::new(
            config.context_policy,
            config.model_context_window,
        ));
        let watch_valve = valve.clone();
        let job_bridge = super::job_events::SessionJobBridge::new(shell.jobs().events());
        let mut builder = AgentBuilder::new(llm)
            .hooks(hooks)
            .system_layout(tag::layout())
            .request_parameters(config.request_parameters.clone())
            .prompt_cache(session_prompt_cache(
                config.session_id.as_str(),
                config.prompt_cache_epoch,
            ))
            .claude_cache_ttl(crate::cache_lifetime::claude_cache_ttl(cache_lifetime))
            .cache_lifetime(cache_lifetime)
            .context_policy(config.context_policy)
            .max_iterations(effective_max_iterations)
            .connectivity(config.connectivity.clone())
            .approver(permissions.clone())
            .fork_source(shared_terminal_commands.fork_source.clone())
            .subagents(subagent_tracker.runs().clone())
            .context_source(PreCompactionAlert::new(gauge.clone()))
            .context_source(loops.alerts())
            .context_source(super::host_command_alerts::HostCommandAlerts::new(
                host_command_notices,
            ));
        if let Some((conditions, events)) = host_load_sources {
            builder = builder.context_source(conditions).context_source(events);
        }
        builder = builder
            .context_source(super::checkout_updates::CheckoutUpdates::new(
                config.db.clone(),
                config.services.checkouts.clone(),
                config.session_id.as_str(),
            ))
            .context_source(JobReports::new(job_bridge.clone(), job_facts_tx.clone()))
            .context_source({
                let mut providers = config.live_resource_providers.clone();
                providers.push(super::live_resources::AnyLiveResourceProvider::new(
                    crate::debug::DebugLiveResourceProvider::new(
                        config.services.debug.clone(),
                        config.session_id.as_str().to_owned(),
                    ),
                ));
                super::live_resources::LiveResourcesContext::new(
                    shell.jobs(),
                    tui_registry.clone(),
                    config.live_browser.clone(),
                    providers,
                )
            });
        let sleep_seen_epoch = Arc::new(AtomicU64::new(0));
        let swarm_service = config.services.swarm();
        let swarm_seen = crate::swarm::SwarmSeenState::new();
        if !is_truman_simulator {
            if let Some(notices) = edit_bypass_notices {
                builder = builder
                    .context_source(super::edit_bypass_alerts::EditBypassAlerts::new(notices));
            }
            let spec = crate::tasks_md::schema::document_spec(&config.limits.tasks_lines());
            builder = builder.context_source(LanguageAlerts::new(
                language_guard.clone(),
                Some(DocumentFile::new(shell.working_dir(), spec.file())),
            ));
            if let Some(runtime) = hook_runtime.clone() {
                builder = builder
                    .context_source(super::ask_user_tool::OpenQuestionsContext::new(
                        runtime.clone(),
                        config.session_id.as_str(),
                    ))
                    .context_source(super::ci_alert::CiAlertContext::new(
                        runtime.db(),
                        config.session_id.as_str(),
                    ));
            }
            // `tasks.md` follows what the commands above record, and reads the
            // state of the issues and PRs its rows name. Its subagents keep their
            // own under the same schema and stop rule.
            let mut document = WorkingDocument::new(&spec, shell.working_dir(), task_events)
                .with_continue_reminder(crate::tasks_md::schema::continue_reminder())
                .with_work_tracker(AnyWorkTracker::new(
                    super::work_tracker::MayWorkTracker::new(
                        issue_store.clone(),
                        config.db.clone(),
                        &config.sandbox_dir,
                        config.session_id.as_str(),
                        config.cwd.clone(),
                    ),
                ));
            if let Some(runtime) = hook_runtime {
                document = document.with_blocker_resolver(AnyBlockerResolver::new(
                    super::ask_user_tool::AskUserBlockerResolver::new(
                        runtime,
                        config.session_id.as_str(),
                    ),
                ));
            }
            if let Some(sleep) = config.sleep.clone() {
                builder = builder.context_source(crate::sleep::SleepConditions::new(
                    sleep,
                    config.session_id.as_str(),
                    sleep_seen_epoch.clone(),
                ));
            }
            if let Some(swarm) = swarm_service.clone() {
                builder = builder.context_source(crate::swarm::SwarmConditions::new(
                    swarm,
                    config.session_id.as_str(),
                    swarm_seen.clone(),
                ));
            }
            builder = builder.context_source(document);
        }
        if let Some(clock) = config.clock.clone() {
            builder = builder.clock(clock);
        }
        if let Some(compaction) = config.compaction_llm.clone() {
            builder = builder.compaction_model(compaction.llm, compaction.parameters);
        }
        let builder = toolkit.register(builder, &shell, Some(valve));
        let native_tools = builder.tool_definitions();
        let mut agent = builder.build();
        runtime_system_context.reconcile(agent.context_mut());
        let agent_path = AgentPath::of(agent.identity());
        let watch = RunWatch::new(
            agent_path.clone(),
            gauge,
            watch_valve,
            config.context_policy.compaction_floor,
        )
        .with_read_epochs(read_epochs.clone());

        let named_commands = command_descriptions
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        Ok(Self {
            inner: agent,
            sandbox_dir: shell.working_dir().clone(),
            job_events: job_bridge,
            prior_jobs,
            tui_registry,
            tools,
            environment: config.environment,
            job_facts_tx,
            job_facts,
            interrupted: false,
            sleep: config.sleep,
            sleep_seen_epoch,
            swarm: swarm_service,
            swarm_seen,
            shell,
            grants,
            readonly_checkouts,
            permissions,
            session_id: config.session_id,
            may_dir: config.may_dir,
            memories_dir,
            skills_dir,
            provider_id: config.provider_id,
            model_id: config.model_id,
            provider_fingerprint: config.provider_fingerprint,
            model_context_window: config.model_context_window,
            context_policy: config.context_policy,
            command_descriptions,
            core_commands,
            commands: registry,
            named_commands,
            native_tools,
            runtime_system_context,
            subagent_tracker,
            btw_llm,
            language_guard,
            compaction_requested,
            loops,
            watch,
            agent_path,
            read_epochs,
            runtime_context_fresh: true,
            workspace_sync_key,
            secret_names_cache: None,
            _fork_registration: fork_registration,
            db: config.db,
            live_config: config.live_config,
            session_role: config.session_role,
            truman_mode: config.truman_mode,
            execution_mode: config.execution_mode,
            fusion_pair,
            edit_tracker,
            shared_grants: config.shared_grants,
            network_restricted,
            non_interactive: config.non_interactive,
            description_policy: config.description_policy,
            issue_backend,
            works_in_clone,
        })
    }

    /// Prepares the shared execution assembly for a delegated worker under
    /// `authority`: the same tools, sandbox, network policy, permissions and
    /// command table a session gets, with escalations routed through the
    /// owning bot instead of the user.
    ///
    /// # Errors
    /// Returns [`MayAgentError`] on the same preparation failures as a
    /// session build.
    pub(crate) async fn delegate_execution(
        config: &MayAgentConfig,
        authority: &DelegateAuthority,
    ) -> Result<DelegateExecution, MayAgentError> {
        let prepared = Self::prepare_execution(config, Some(authority)).await?;
        let commands = build_commands(
            &prepared.shared_terminal_commands.descriptions,
            prepared.registry.command_sets(),
        );
        Ok(DelegateExecution {
            shell: prepared.shell,
            toolkit: prepared.toolkit,
            permissions: prepared.permissions,
            fork_source: prepared.shared_terminal_commands.fork_source,
            subagent_tracker: prepared.subagent_tracker,
            commands,
        })
    }

    /// Create a `MayAgent` for a session from the May config plus the
    /// session-scoped inputs in `input`.
    ///
    /// # Errors
    ///
    /// Returns [`MayAgentError`] when resolving the provider runtime fails,
    /// the SSH attachments for the profile cannot be loaded, or
    /// [`MayAgent::new`] fails.
    pub async fn from_config_with_model_and_permissions(
        may_config: &MayConfig,
        input: MayAgentSessionInput<'_>,
    ) -> Result<Self, MayAgentError> {
        let config = Box::pin(Self::session_config(may_config, input)).await?;
        Box::pin(Self::new(config)).await
    }

    /// Resolves the [`MayAgentConfig`] of a session from the May config.
    ///
    /// # Errors
    ///
    /// Returns [`MayAgentError`] when resolving the provider runtime fails
    /// or the SSH attachments for the profile cannot be loaded.
    pub async fn session_config(
        may_config: &MayConfig,
        input: MayAgentSessionInput<'_>,
    ) -> Result<MayAgentConfig, MayAgentError> {
        let MayAgentSessionInput {
            sandbox_dir,
            may_dir,
            cwd,
            session_id,
            workspace_request_broker,
            ask_user_broker,
            db,
            model,
            pushed_providers,
            reasoning_effort,
            prompt_cache_epoch,
            profile_id,
            permission_approver,
            live_config,
            agent_messaging,
            profile_persona,
            profile_memories,
            memory_off,
            non_interactive,
            plan_state,
            execution_mode,
            location,
            task_broker,
            session_prompts,
            tunnel_broker,
            browser_broker,
            acp_host,
            #[cfg(target_os = "macos")]
            computer,
            register_skills_broker,
            environment,
            tool_distribution,
            tool_environments,
            job_server,
            provider_attempt,
            subagent_tracker,
            connectivity,
            rules_import,
            limits,
            services,
            model_context_window,
            sleep,
            session_role,
            truman_mode,
            shared_grants,
            shared_jobs,
            tui_registry,
            live_browser,
            live_resource_providers,
        } = input;
        let providers = super::Providers::new(may_config, &pushed_providers);
        let selector = super::provider::parse_model_selector(model)?;
        let redactor = crate::secrets::SecretRedactor::for_session(&may_dir, session_id.as_str());
        let (resolved_provider, ssh_servers, secrets) = futures_util::future::try_join3(
            resolve_provider_runtime(providers, &selector, provider_attempt, &redactor),
            async {
                crate::profile::resolve_attached_ssh_servers(
                    &db,
                    profile_id.as_deref(),
                    &may_config.ssh_servers,
                )
                .await
                .map_err(|error| {
                    MayAgentError::Sandbox(format!(
                        "failed to load SSH attachments for profile {profile_id:?}: {error}"
                    ))
                })
            },
            async {
                let store = crate::secrets::SecretStore::new(&may_dir);
                let cfg = may_config.clone();
                let sid = session_id.as_str().to_string();
                blocking::unblock(move || {
                    crate::secrets::Secrets::load_for_session(&store, &cfg, &sid)
                })
                .await
                .map_err(MayAgentError::from)
            },
        )
        .await?;
        let provider_id = resolved_provider.provider_id;
        let provider_fingerprint =
            super::provider::candidate_provider_key(providers, &selector, provider_attempt)
                .map_or(0, |(_, fingerprint)| fingerprint);
        let llm = resolved_provider
            .llm
            .with_context_window(model_context_window);
        let mut request_parameters =
            super::provider::session_request_parameters(providers, &selector, reasoning_effort);
        if truman_mode.is_some() {
            crate::truman::disable_hosted_web_tools(&mut request_parameters);
        }

        let (ask_models, compaction_llm) = futures_util::future::try_join(
            super::provider::resolve_ask_tier_models(
                providers,
                &provider_id,
                selector.model_id(),
                &llm,
                reasoning_effort,
                &redactor,
            ),
            super::provider::resolve_compaction_model(
                providers,
                &provider_id,
                selector.model_id(),
                &redactor,
            ),
        )
        .await?;
        let advertised_cache_lifetime = providers
            .get(&provider_id)
            .map(|provider| provider.instance.cache_lifetime)
            .ok_or_else(|| {
                MayAgentError::Llm(format!("provider '{provider_id}' is not configured"))
            })?;
        // Fusion mode configures a 1-hour cache lifetime (and matching 1h provider
        // TTL where supported), skipping permanent-cache backends.
        let cache_lifetime = effective_cache_lifetime(
            advertised_cache_lifetime,
            execution_mode.is_fusion() || session_role.is_sidekick(),
        );
        let subagent_models = {
            let may_config = Arc::new(may_config.clone());
            let pushed_providers = pushed_providers.clone();
            let redactor = redactor.clone();
            let disable_hosted_web = truman_mode.is_some();
            let resolve = crate::subagent::SubagentModelResolver::new(
                move |selector: &crate::ModelSelector, effort: Option<ReasoningEffort>| {
                    let may_config = may_config.clone();
                    let pushed_providers = pushed_providers.clone();
                    let redactor = redactor.clone();
                    let selector = selector.clone();
                    Box::pin(async move {
                        let providers = super::Providers::new(&may_config, &pushed_providers);
                        let provider_id = selector.provider_id().to_string();
                        let provider = providers.get(&provider_id).ok_or_else(|| {
                            anyhow::anyhow!(
                                "provider '{provider_id}' is not configured; run `models` to see the models a call may run on"
                            )
                        })?;
                        if let Some(effort) = effort {
                            let provider_type = provider.instance.resolve_type(&provider_id);
                            may_config::effort::validate_model_effort(
                                &selector,
                                Some(provider_type),
                                effort,
                            )
                            .map_err(|error| anyhow::anyhow!("{error}"))?;
                        }
                        let llm = super::provider::build_cloud_provider_from_instance(
                            &provider_id,
                            &provider,
                            selector.model_id(),
                            &redactor,
                        )
                        .await
                        .map_err(|error| anyhow::anyhow!("failed to build '{selector}': {error}"))?
                        .with_context_window(
                            crate::models::resolve_context_window(
                                &[],
                                &provider_id,
                                selector.model_id(),
                            ),
                        );
                        let mut parameters = super::provider::request_parameters_for(
                            &provider_id,
                            Some(&provider.instance),
                            selector.model_id(),
                            effort,
                        );
                        if disable_hosted_web {
                            crate::truman::disable_hosted_web_tools(&mut parameters);
                        }
                        Ok(crate::agent::ModelSlot::new(llm, parameters))
                    })
                },
            );
            Some(resolve)
        };
        let tier_listings: Vec<_> = [
            crate::subagent::Tier::Advanced,
            crate::subagent::Tier::Balanced,
            crate::subagent::Tier::Fast,
        ]
        .into_iter()
        .map(|tier| (tier, providers.tier_entries(tier.as_model_tier())))
        .collect();
        let mut provider_types = std::collections::BTreeMap::new();
        for pid in std::iter::once(provider_id.as_str()).chain(tier_listings.iter().flat_map(
            |(_, entries)| {
                entries
                    .iter()
                    .map(may_protocol::model_selector::TierModel::provider_id)
            },
        )) {
            if !provider_types.contains_key(pid)
                && let Some(resolved) = providers.get(pid)
            {
                provider_types.insert(pid.to_string(), resolved.instance.resolve_type(pid));
            }
        }
        let model_listing = crate::agent::models_tool::ModelListing {
            session: crate::ModelSelector::new(
                provider_id.clone(),
                selector.model_id().to_string(),
            ),
            tiers: tier_listings,
            provider_types,
        };
        Ok(MayAgentConfig {
            subagent_tracker,
            connectivity,
            subagent_models,
            model_listing,
            tool_distribution,
            tool_environments,
            job_server,
            command_priority: may_config.sandbox.command_priority,
            llm,
            model_id: selector.model_id().to_string(),
            provider_id,
            provider_fingerprint,
            ask_models,
            compaction_llm,
            cache_lifetime,
            context_policy: may_config.context.policy(),
            clock: None,
            sandbox_dir,
            may_dir,
            cwd,
            session_id,
            profile_id,
            max_iterations: may_config.max_iterations,
            languages: may_config.language.languages(),
            workspace_request_broker,
            ask_user_broker,
            image_generator: resolve_image_generator_config(may_config),
            ssh_servers,
            permission_approver,
            live_config,
            agent_messaging,
            environment,
            edit_mode: may_config.experimental.edit_mode,
            profile_persona,
            profile_memories,
            memory_off,
            non_interactive,
            description_policy: crate::shell::description_policy_for(
                may_config.preferences.tool_description_mode,
                non_interactive,
            ),
            plan_state,
            execution_mode,
            network_policy: may_config
                .preferences
                .network_policy
                .compile()
                .map_err(|error| MayAgentError::Sandbox(error.to_string()))?,
            secrets,
            location,
            task_broker,
            session_prompts,
            tunnel_broker,
            browser_broker,
            acp: acp_host,
            #[cfg(target_os = "macos")]
            computer,
            register_skills_broker,
            timezone: may_config.time.user_timezone(),
            host_load: may_config.host_load.monitor_config(),
            host_reader: None,
            model_context_window,
            request_parameters,
            prompt_cache_epoch,
            db,
            rules_import,
            limits,
            services,
            sleep,
            session_role,
            truman_mode,
            shared_grants,
            shared_jobs,
            tui_registry,
            live_browser,
            live_resource_providers,
        })
    }

    /// Runs a query; [`MayRun::drive`] hands its events to the caller.
    pub fn run(
        &mut self,
        prompt: &str,
        attachments: impl IntoIterator<Item = LlmAttachment>,
    ) -> MayRun<impl Future<Output = Result<(), AgentError>> + '_> {
        self.interrupted = false;
        self.runtime_context_fresh = false;
        self.loops.begin_run();
        if let Some(tracker) = &self.edit_tracker {
            tracker.begin_turn();
        }
        MayRun::new(self.inner.run(prompt, attachments), self.watch.clone())
    }

    /// Runs a query after persisting per-turn hidden context as a regular
    /// system message.
    pub fn run_with_hidden_context(
        &mut self,
        prompt: &str,
        hidden_context: Option<&str>,
        attachments: impl IntoIterator<Item = LlmAttachment>,
    ) -> MayRun<impl Future<Output = Result<(), AgentError>> + '_> {
        if let Some(hidden_context) = hidden_context
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            self.inner.push_message(LlmMessage::system(hidden_context));
        }
        self.run(prompt, attachments)
    }

    /// Continues the conversation without a new user message, for the model
    /// to act on what a background command reported. Driven like
    /// [`Self::run`].
    pub fn resume(&mut self) -> MayRun<impl Future<Output = Result<(), AgentError>> + '_> {
        self.interrupted = false;
        self.runtime_context_fresh = false;
        self.loops.begin_run();
        if let Some(tracker) = &self.edit_tracker {
            tracker.begin_turn();
        }
        MayRun::new(self.inner.resume(), self.watch.clone())
    }

    /// The loop that made the last run end, once: the turn runner tells the
    /// session's clients why the turn ended.
    #[must_use]
    pub fn take_loop_stop(&self) -> Option<LoopPattern> {
        self.loops.take_stop()
    }

    /// Waits, between runs, for a fact about the session's jobs that the
    /// agent has yet to read: a detached command ended, a monitor reported,
    /// a job blocked on its stdin. The facts are put into the context, and
    /// the wake says whether the model has something to act on, which the
    /// host continues with [`Self::resume`]. Cancel-safe: nothing is taken
    /// until the wait completes.
    pub async fn wait_background(&mut self) -> BackgroundWake {
        loop {
            let first = self.job_events.recv().await;
            let hooks = self.job_events.hooks();
            let mut report = JobReport::default();
            report.take(first, &self.job_facts_tx, &hooks);
            while let Some(event) = self.job_events.try_recv() {
                report.take(event, &self.job_facts_tx, &hooks);
            }
            for completion in report.discarded {
                completion.take().await;
            }
            if report.alerts.is_empty() && report.pending.is_empty() && !report.needs_model {
                continue;
            }
            for alert in report.alerts {
                self.inner
                    .context_mut()
                    .push_block_alert(&aither_agent::Block::new("system-reminder", alert));
            }
            let decision =
                crate::agent::wake::decide(crate::agent::wake::WakeCause::BackgroundCompletion {
                    needs_model: report.needs_model,
                    interrupted: self.interrupted,
                });
            return BackgroundWake {
                pending: report.pending,
                starts_run: decision == crate::agent::wake::WakeDecision::Start,
            };
        }
    }

    /// Connects surviving pre-rewind shell queues, rewound-job filtering, and
    /// any pre-rewind completions restored across a conversation rewind.
    pub fn attach_session_job_hooks(
        &mut self,
        prior_events: Vec<ShellEvents>,
        prior_jobs: Vec<aither_sandbox::Jobs>,
        hooks: super::job_events::SessionJobHooks,
        restored_alerts: Vec<String>,
    ) {
        self.job_events.configure(prior_events, hooks);
        self.prior_jobs.set(prior_jobs);
        for alert in restored_alerts {
            self.inner
                .context_mut()
                .push_block_alert(&aither_agent::Block::new("system-reminder", alert));
        }
    }

    /// Transcript `seq` the next item pushed into this agent's context will
    /// receive.
    #[must_use]
    pub fn next_transcript_seq(&self) -> i64 {
        i64::try_from(self.inner.context().checkpoint().fork_point()).unwrap_or(i64::MAX)
    }

    /// The user stopped the run: what the session's jobs report from now on
    /// waits for the user's next input instead of starting a run.
    pub const fn interrupt(&mut self) {
        self.interrupted = true;
    }

    /// Where the facts of the session's main-agent jobs queue, for the
    /// clients that show them: the agent tells one when it reads the fact,
    /// whether a run or the idle wait does.
    #[must_use]
    pub fn job_facts(&self) -> async_channel::Receiver<JobFact> {
        self.job_facts.clone()
    }

    /// Carries out the compaction the `compact` tool asked for, if the last
    /// run ended for one: the handoff replaces the conversation and the
    /// context is persisted as the run holding `fence`. Returns whether a
    /// request was handled so the host can resume the turn.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when generating the handoff fails.
    pub async fn compact_requested(
        &mut self,
        db: &ChatDb,
        fence: &RunFence,
        reporter: &CompactionReporter,
    ) -> Result<bool, AgentError> {
        if !self.compaction_requested.swap(false, Ordering::AcqRel) {
            return Ok(false);
        }
        let compacted = self.compact_reporting(None, reporter).await;
        if let Ok(Some(_)) = &compacted
            && let Err(error) =
                crate::session::persist_agent_context_snapshot(db, fence, self.inner_mut()).await
        {
            tracing::warn!(session_id = %fence.session_id, %error, "failed to persist the compacted context");
        }
        compacted.map(|_| true)
    }

    /// One-shot query.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when the underlying agent run fails.
    pub async fn query(&mut self, prompt: &str) -> Result<String, AgentError> {
        self.sync_runtime_context().await;
        self.runtime_context_fresh = false;
        Box::pin(self.inner.query(prompt)).await
    }

    /// Preview the exact request message sequence for the next turn.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when the model profiles cannot be fetched
    /// during initialization.
    pub async fn preview_request_messages(
        &mut self,
        prompt: &str,
        attachments: impl IntoIterator<Item = LlmAttachment>,
    ) -> Result<Vec<LlmMessage>, AgentError> {
        self.sync_runtime_context().await;
        self.inner
            .preview_request_messages(prompt, attachments)
            .await
    }

    /// Preview the exact request message sequence for the next turn with hidden context.
    ///
    /// Mirrors [`run_with_hidden_context`](Self::run_with_hidden_context): the
    /// hidden context is appended as a regular system message at the
    /// conversation tail. The preview is assembled against a fork of the
    /// context installed for the duration of the call, so the live
    /// conversation is never mutated.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when the model profiles cannot be fetched
    /// during initialization.
    pub async fn preview_request_messages_with_hidden_context(
        &mut self,
        prompt: &str,
        hidden_context: Option<&str>,
        attachments: impl IntoIterator<Item = LlmAttachment>,
    ) -> Result<Vec<LlmMessage>, AgentError> {
        self.sync_runtime_context_for_turn().await;
        // aither populates the static system blocks into `Agent::context`
        // during the first request assembly; they must land on the live
        // context, not on the fork that is discarded below. `profile` is set
        // by that same first assembly, so a missing profile means the context
        // has not been initialized yet.
        if self.inner.profile().is_none() {
            let snapshot = self.inner.snapshot_context_window().await?;
            self.watch.estimated(
                snapshot.metrics.estimated_tokens,
                snapshot.metrics.context_window,
            );
        }
        let mut preview_context = self.inner.context().fork();
        if let Some(hidden_context) = hidden_context
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            preview_context.push(LlmMessage::system(hidden_context));
        }
        std::mem::swap(self.inner.context_mut(), &mut preview_context);
        let preview = self
            .inner
            .preview_request_messages(prompt, attachments)
            .await;
        std::mem::swap(self.inner.context_mut(), &mut preview_context);
        preview
    }

    /// Measure the context window for the `/context` command.
    ///
    /// Runtime system blocks are reconciled first, so the report describes
    /// the same state the next request would be assembled from. Token counts
    /// are estimates at ~4 bytes per token — the heuristic the agent itself
    /// uses for context budgeting.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when the model profiles cannot be fetched
    /// during initialization.
    pub async fn context_report(
        &mut self,
    ) -> Result<may_protocol::context_report::ContextReport, AgentError> {
        self.sync_runtime_context().await;
        let snapshot = self.inner.snapshot_context_window().await?;
        Ok(may_protocol::context_report::ContextReport::assemble(
            &self.model_id,
            &self.provider_id,
            &may_protocol::context_report::ToolInventory {
                named_commands: &self.named_commands,
                native_tools: &self.native_tools,
            },
            self.inner.context(),
            &snapshot.metrics,
            snapshot.phase,
            &self.context_policy,
        ))
    }

    /// Verbatim request transcript for `/context dump`.
    ///
    /// Same measurement discipline as [`Self::context_report`]: runtime
    /// blocks are reconciled first, so the transcript shows the state the
    /// next request would be assembled from.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when the model profiles cannot be fetched
    /// during initialization.
    pub async fn context_dump(&mut self) -> Result<ContextDump, AgentError> {
        self.sync_runtime_context().await;
        let snapshot = self.inner.snapshot_context_window().await?;
        Ok(ContextDump::assemble(
            &self.model_id,
            &self.provider_id,
            self.session_id.as_str(),
            &snapshot,
        ))
    }

    /// The messages the next request would carry: the system prefix, the
    /// compaction handoff, the kept conversation and the volatile tail.
    ///
    /// A pure read for a side request. Unlike [`Self::context_dump`] it
    /// reconciles no runtime block, so the system prefix is exactly the one
    /// the last request sent and a provider's prefix cache still hits.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when the model profiles cannot be fetched
    /// during initialization.
    pub async fn context_messages(&mut self) -> Result<Vec<LlmMessage>, AgentError> {
        Ok(self.inner.snapshot_context_window().await?.messages)
    }

    /// Builds a prefix-preserving, tool-disabled side [`LLMRequest`] from this
    /// agent's current context (carrying its active tool definitions,
    /// read-only prompt-cache parameters, and `ToolChoice::None`) with `extra`
    /// messages appended.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when the model profiles cannot be fetched during
    /// initialization.
    pub async fn side_request(
        &mut self,
        extra: impl IntoIterator<Item = LlmMessage>,
    ) -> Result<aither_core::llm::LLMRequest, AgentError> {
        self.inner.side_request(extra).await
    }

    /// Get session ID.
    #[must_use]
    pub const fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Shared handle to the session's runtime grants.
    #[must_use]
    pub fn grants(&self) -> Grants {
        self.grants.clone()
    }

    /// Get session sandbox directory.
    #[must_use]
    pub fn sandbox_dir(&self) -> PathBuf {
        self.sandbox_dir.clone()
    }

    /// Execution environment of this running agent (`Local` or `Container`).
    #[must_use]
    pub const fn environment(&self) -> &AgentEnvironment {
        &self.environment
    }

    /// The session's shell: its jobs and events.
    #[must_use]
    pub const fn shell(&self) -> &Arc<SessionShell> {
        &self.shell
    }

    /// The wrapped agent, for context-snapshot persistence.
    pub const fn inner_mut(&mut self) -> &mut MayAgentInner {
        &mut self.inner
    }

    /// Background jobs of this session's shell. Cloneable handle — the TUI
    /// polls it for `/jobs` and kills by pid.
    #[must_use]
    pub fn jobs(&self) -> aither_sandbox::Jobs {
        self.shell.jobs()
    }

    /// Registry of open interactive `tui` PTY sessions owned by this agent.
    #[must_use]
    pub const fn tui_registry(&self) -> &super::tui_tool::TuiRegistry {
        &self.tui_registry
    }

    /// Registry of in-flight `subagent` command runs.
    /// Cloneable handle — the TUI lists and cancels individual runs.
    #[must_use]
    pub fn subagent_runs(&self) -> aither_agent::SubagentRuns {
        self.subagent_tracker.runs().clone()
    }

    /// The model for side requests (`/btw`, prompt suggestions, recaps):
    /// the agent's provider, running outside the agent so answers never
    /// enter its history, under the prompt-cache key the agent's next
    /// request carries so the provider places both on the same cache shard.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when the model profiles cannot be fetched
    /// during initialization.
    pub async fn side_model(&mut self) -> Result<ModelSlot<ProviderLlm>, AgentError> {
        let epoch = self
            .inner
            .snapshot_context_window()
            .await?
            .metrics
            .prompt_cache_epoch;
        Ok(side_slot(&self.btw_llm, self.session_id.as_str(), epoch))
    }

    /// The language guard the agent was built with; its commands and the
    /// session's aux requests share its languages.
    #[must_use]
    pub fn language_guard(&self) -> LanguageGuard {
        self.language_guard.clone()
    }

    /// Tracker shared with this session's `subagent` IPC command — the TUI
    /// reads live per-run stats off it for the jobs panel and status bar.
    #[must_use]
    pub fn subagent_tracker(&self) -> may_client::subagent_tracker::SubagentTracker {
        self.subagent_tracker.clone()
    }

    /// Selected provider ID for the current request.
    #[must_use]
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    /// Whether this agent was built for a non-interactive session.
    #[must_use]
    pub const fn is_non_interactive(&self) -> bool {
        self.non_interactive
    }

    /// The `terminal` tool description policy this agent was built with.
    #[must_use]
    pub const fn description_policy(&self) -> aither_sandbox::DescriptionPolicy {
        self.description_policy
    }

    /// The agent's model as the request log names it: `provider::model`.
    #[must_use]
    pub fn model_selector(&self) -> crate::ModelSelector {
        crate::ModelSelector::new(&self.provider_id, &self.model_id)
    }

    /// Model context window resolved for this agent.
    #[must_use]
    pub const fn model_context_window(&self) -> Option<u32> {
        self.model_context_window
    }

    /// The agent's prompt-cache entry; clones keep observing it after the
    /// agent is gone.
    #[must_use]
    pub fn cache_warmth(&self) -> aither_agent::CacheWarmth {
        self.inner.cache_warmth()
    }

    /// How long the provider's prompt-cache entry for this agent stays warm
    /// without a hit.
    #[must_use]
    pub const fn cache_lifetime(&self) -> aither_agent::context::CacheLifetime {
        self.inner.cache_lifetime()
    }

    /// The Claude breakpoint retention this agent's requests ask for.
    #[must_use]
    pub const fn claude_cache_ttl(&self) -> aither_core::llm::model::ClaudePromptCacheTtl {
        self.inner.claude_cache_ttl()
    }

    /// The agent's model, which counts streamed text in tokens
    /// ([`LanguageModel::count_text`]) while a run holds the agent.
    #[must_use]
    pub fn counting_model(&self) -> ProviderLlm {
        self.btw_llm.llm.clone()
    }

    /// Stop every shell job that is still running for this agent.
    pub async fn kill_running_terminal_jobs(&self) -> usize {
        self.shell.jobs().kill_all().await
    }

    /// Names of the terminal IPC commands registered on this agent.
    #[must_use]
    pub fn named_commands(&self) -> &[String] {
        &self.named_commands
    }

    /// Exports the agent's restart-safe checkpoint.
    ///
    /// # Errors
    /// Fails when the checkpoint cannot be serialized.
    pub async fn export_checkpoint(&mut self) -> Result<aither_agent::AgentCheckpoint, AgentError> {
        self.inner.export_checkpoint().await
    }

    /// Appends `message` to the conversation.
    pub fn push_message(&mut self, message: aither_core::llm::Message) {
        self.inner.push_message(message);
    }

    /// How long from now the idle compaction is due; see
    /// [`Agent::idle_compaction_due_in`].
    #[must_use]
    pub fn idle_compaction_due_in(&self) -> Option<std::time::Duration> {
        self.inner.idle_compaction_due_in()
    }

    /// Planned idle prompt-cache keep-warm timing for this agent.
    ///
    /// In Fusion mode (for both lead and companion sidekick), this evaluates the
    /// unified pair predicate shared across both agents; non-Fusion sessions keep
    /// the standard detached-job economics check.
    pub async fn keep_warm_plan(&self) -> crate::fusion::KeepWarmPlan {
        let aither_agent::context::CacheLifetime::Limited(lifetime) = self.inner.cache_lifetime()
        else {
            return crate::fusion::KeepWarmPlan::default();
        };
        let Some(cold_in) = self.inner.cache_warmth().cold_in() else {
            return crate::fusion::KeepWarmPlan::default();
        };
        if (self.execution_mode.is_fusion() || self.session_role.is_sidekick())
            && let Some(pair) = &self.fusion_pair
        {
            let grace = self
                .live_config
                .as_ref()
                .map_or(std::time::Duration::from_mins(15), |cfg| {
                    cfg.load().experimental.fusion_keep_warm_grace
                });
            return pair
                .evaluate_plan(
                    &self.db,
                    jiff::Timestamp::now().as_millisecond(),
                    grace,
                    Some(cold_in),
                    lifetime,
                )
                .await;
        }
        let jobs = self.shell.jobs().list().await;
        let Some(due) = super::keep_warm::refresh_in(Some(cold_in), lifetime, &jobs) else {
            return crate::fusion::KeepWarmPlan::default();
        };
        // A running job that outlives the entry is a near-certain
        // continuation; refresh only when it still pays for itself.
        if self
            .inner
            .keep_warm_economics(1.0)
            .is_some_and(|economics| !economics.warm)
        {
            return crate::fusion::KeepWarmPlan::default();
        }
        crate::fusion::KeepWarmPlan {
            refresh_in: Some(due),
            recheck_in: None,
        }
    }

    /// Shared Fusion pair state handle when this agent belongs to a Fusion pair.
    #[must_use]
    pub fn fusion_pair_handle(&self) -> Option<Arc<crate::fusion::FusionPairState>> {
        self.fusion_pair.clone()
    }

    /// How long from now the idle agent's cache entry is to be refreshed, or
    /// `None` when no refresh is due.
    pub async fn keep_warm_due_in(&self) -> Option<std::time::Duration> {
        self.keep_warm_plan().await.refresh_in
    }

    /// Refreshes the idle agent's cache entry with a one-token request whose
    /// output is dropped; see [`Agent::keep_cache_warm`]. `None` when there
    /// was nothing to refresh.
    ///
    /// # Errors
    /// Fails when the refresh request cannot run.
    pub async fn keep_cache_warm(&mut self) -> Result<Option<aither_core::llm::Usage>, AgentError> {
        self.inner.keep_cache_warm().await
    }

    /// Compacts the idle session once it is due; see
    /// [`Agent::compact_when_idle`].
    ///
    /// # Errors
    /// Fails when the compaction request cannot run.
    #[cfg(any(test, feature = "testing"))]
    pub async fn compact_when_idle(&mut self) -> Result<Option<CompactResult>, AgentError> {
        self.compact_when_idle_reporting(&CompactionReporter::silent())
            .await
    }

    /// [`Self::compact_when_idle`], reporting its progress to `reporter`.
    ///
    /// # Errors
    /// Fails when the compaction request cannot run.
    pub async fn compact_when_idle_reporting(
        &mut self,
        reporter: &CompactionReporter,
    ) -> Result<Option<CompactResult>, AgentError> {
        let compacted = reporter.drive(self.inner.compact_when_idle()).await;
        self.compaction_landed(&compacted);
        compacted
    }

    /// Compacts the conversation, reporting its progress to `reporter`.
    ///
    /// # Errors
    /// Fails when the compaction request cannot run.
    pub async fn compact_reporting(
        &mut self,
        focus: Option<&str>,
        reporter: &CompactionReporter,
    ) -> Result<Option<CompactResult>, AgentError> {
        let compacted = reporter.drive(self.inner.compact(focus)).await;
        self.compaction_landed(&compacted);
        compacted
    }

    /// What follows a compaction, whether it applied or not: the valve and
    /// the warning learn its size. Exchanges marked kept were retained in
    /// place by the compaction itself.
    fn compaction_landed(&self, compacted: &Result<Option<CompactResult>, AgentError>) {
        self.watch.ended(matches!(compacted, Ok(Some(_))));
    }

    #[cfg(test)]
    pub(crate) async fn compact(
        &mut self,
        focus: Option<&str>,
    ) -> Result<Option<CompactResult>, AgentError> {
        self.compact_reporting(focus, &CompactionReporter::silent())
            .await
    }

    /// Restores `checkpoint` into the agent and reconciles runtime context.
    ///
    /// # Errors
    /// Fails when the checkpoint cannot be applied.
    pub fn restore_checkpoint(
        &mut self,
        checkpoint: aither_agent::AgentCheckpoint,
    ) -> Result<(), AgentError> {
        self.inner.restore_checkpoint(checkpoint)?;
        self.read_epochs.bump(&self.agent_path);
        self.runtime_system_context
            .reconcile(self.inner.context_mut());
        Ok(())
    }

    /// Clear conversation history.
    pub fn clear_history(&mut self) {
        self.inner.clear_history();
        self.read_epochs.bump(&self.agent_path);
    }

    /// Synchronizes the sleep source's seen state after restoring a warm
    /// checkpoint so an already-delivered sleep alert is not repeated until
    /// sleep ends or cold reassembly clears it.
    ///
    /// # Panics
    /// Panics when the sleep reading cannot be interpreted.
    pub async fn mark_restored_sleep_seen(&self) {
        let Some(sleep) = &self.sleep else {
            return;
        };
        if sleep.is_told(self.session_id.as_str()).await {
            let reading = sleep.read().await;
            if reading.asleep {
                self.sleep_seen_epoch
                    .store(reading.epoch.max(1), Ordering::Relaxed);
            }
        }
    }

    /// Synchronizes the swarm protocol alert state after restoring a warm checkpoint.
    ///
    /// Ensures an already-delivered `board_epoch` alert is not repeated until
    /// compaction or board recreation.
    pub async fn mark_restored_swarm_seen(&self) {
        let Some(swarm) = &self.swarm else {
            return;
        };
        if let Ok(state) = swarm
            .db()
            .get_swarm_session_state(self.session_id.as_str())
            .await
            && state.told_epoch > 0
        {
            self.swarm_seen
                .restore(state.told_workdir, state.told_epoch);
        }
    }

    /// Synchronizes runtime-generated system context for a turn when the agent
    /// may have changed since it was constructed (or after prior turns); skips
    /// redundant disk/tokenizer work on an untouched freshly built agent and
    /// avoids re-syncing between preview and turn execution within the same turn.
    pub async fn sync_runtime_context_for_turn(&mut self) {
        if self.runtime_context_fresh {
            return;
        }
        self.sync_runtime_context().await;
    }

    /// Synchronizes runtime-generated system context into the agent's context.
    pub async fn sync_runtime_context(&mut self) {
        if let Some(swarm) = &self.swarm
            && let Err(error) = swarm.reconcile().await
        {
            tracing::warn!(session_id = %self.session_id, %error, "failed to reconcile swarm before syncing runtime context");
        }
        let handoff = handoff_markdown(self.inner.context());
        let params = self.inner.parameters().clone();
        let command_descriptions = &self.command_descriptions;
        let core_commands = &self.core_commands;
        let skills_dir = &self.skills_dir;
        let runtime_system_context = &mut self.runtime_system_context;
        let inner_context = self.inner.context_mut();
        let ((), capabilities_res) = futures_lite::future::zip(
            runtime_system_context.sync_live_files(inner_context, handoff.as_deref()),
            build_capabilities(
                command_descriptions,
                core_commands,
                &params,
                skills_dir,
                self.network_restricted,
                self.truman_mode.is_some(),
            ),
        )
        .await;
        // A skill may have been added, changed or removed since the last turn.
        match capabilities_res {
            Ok(capabilities) => self.runtime_system_context.set_capabilities(capabilities),
            Err(error) => {
                tracing::warn!(%error, "failed to refresh skill catalog capabilities");
            }
        }
        // An MCP server may have added or dropped a tool since the last turn.
        self.runtime_system_context.set_commands(build_commands(
            &self.command_descriptions,
            self.commands.command_sets(),
        ));
        self.runtime_system_context
            .reconcile(self.inner.context_mut());
        // The conversation may have grown past what the provider last
        // reported, such as a restored or seeded one: the agent's own
        // measure, calibrated against the provider's counts, stands in.
        match self.inner.snapshot_context_window().await {
            Ok(snapshot) => self.watch.estimated(
                snapshot.metrics.estimated_tokens,
                snapshot.metrics.context_window,
            ),
            Err(error) => {
                tracing::warn!(%error, "could not measure the context window");
            }
        }
        self.runtime_context_fresh = true;
    }

    /// Applies every mid-session input change to this running agent in place
    /// without rebuilding it or mutating the cached system prefix.
    ///
    /// # Errors
    ///
    /// Returns [`MayAgentError`] when resolving an updated model/provider,
    /// workspace configuration, network policy, or session secrets fails.
    pub async fn sync_for_turn(&mut self, input: TurnSyncInput<'_>) -> Result<(), MayAgentError> {
        let providers = super::Providers::new(input.may_config, input.pushed_providers);
        let selector = super::provider::parse_model_selector(input.current_model)?;
        let mut request_parameters = super::provider::session_request_parameters(
            providers,
            &selector,
            input.reasoning_effort,
        );
        if self.truman_mode.is_some() {
            crate::truman::disable_hosted_web_tools(&mut request_parameters);
        }

        let candidate_key =
            super::provider::candidate_provider_key(providers, &selector, input.provider_attempt);
        let model_changed = match &candidate_key {
            Some((provider_id, fingerprint)) => {
                provider_id != &self.provider_id
                    || selector.model_id() != self.model_id
                    || *fingerprint != self.provider_fingerprint
                    || input.model_context_window != self.model_context_window
            }
            None => true,
        };
        if model_changed {
            let redactor = crate::secrets::SecretRedactor::for_session(
                &self.may_dir,
                self.session_id.as_str(),
            );
            let resolved_provider =
                resolve_provider_runtime(providers, &selector, input.provider_attempt, &redactor)
                    .await?;
            let llm = resolved_provider
                .llm
                .with_context_window(input.model_context_window);
            self.inner.set_model(llm.clone());
            self.provider_id = resolved_provider.provider_id;
            self.model_id = selector.model_id().to_string();
            self.provider_fingerprint = candidate_key.map_or(0, |(_, fingerprint)| fingerprint);
            self.model_context_window = input.model_context_window;
            self.watch
                .set_window(input.model_context_window.unwrap_or(0));
            self.btw_llm = ModelSlot::new(llm, request_parameters.clone());
        } else if *self.inner.parameters() != request_parameters {
            self.btw_llm.parameters = request_parameters.clone();
        }
        if *self.inner.parameters() != request_parameters {
            self.inner.set_parameters(request_parameters.clone());
        }

        // The provider's advertised retention follows the resolved instance
        // live: a changed or swapped provider's lifetime and breakpoint TTL
        // update the running agent's cache bookkeeping here, not only the
        // next rebuild.
        if let Some(advertised) = providers
            .get(&self.provider_id)
            .map(|provider| provider.instance.cache_lifetime)
        {
            let effective = effective_cache_lifetime(
                advertised,
                self.session_role.is_sidekick() || input.execution_mode.is_fusion(),
            );
            let lifetime: aither_agent::context::CacheLifetime = effective.into();
            if self.inner.cache_lifetime() != lifetime {
                self.inner.set_cache_lifetime(lifetime);
            }
            let ttl = effective.claude_ttl();
            if self.inner.claude_cache_ttl() != ttl {
                self.inner.set_claude_cache_ttl(ttl);
            }
        }

        if self.session_role.is_truman_simulator() {
            return Ok(());
        }

        let skills_dir = profile_skills_dir(&self.may_dir, input.profile_id);
        if self.skills_dir != skills_dir {
            self.skills_dir = skills_dir;
            self.runtime_context_fresh = false;
        }

        let session_paths = SessionPaths::new(self.sandbox_dir.clone());
        let ws_config_path = session_paths.workspace_config();
        let secrets_index_path = self.may_dir.join("secrets.json");
        let (ws_bytes_res, secrets_bytes_res) = futures_lite::future::zip(
            read_optional_file(&ws_config_path),
            read_optional_file(&secrets_index_path),
        )
        .await;

        let next_ws_key = ws_bytes_res.ok().map(|bytes| {
            (
                input.cwd.to_path_buf(),
                bytes,
                input.memory_off,
                self.skills_dir.clone(),
            )
        });
        let workspace_changed = next_ws_key.is_none() || self.workspace_sync_key != next_ws_key;

        let cached_secret_names = match &secrets_bytes_res {
            // An absent secrets.json means no stored secrets in keychain; skip Keychain IPC.
            Ok(None) => Some(Vec::new()),
            Ok(Some(bytes)) => self
                .secret_names_cache
                .as_ref()
                .filter(|(cached, _)| cached == bytes)
                .map(|(_, names)| names.clone()),
            Err(_) => None,
        };

        let (workspace_res, secrets_res) = futures_lite::future::zip(
            async {
                if !workspace_changed {
                    return Ok(None);
                }
                let sandbox_dir = self.sandbox_dir.clone();
                let cwd = input.cwd.to_path_buf();
                let ws_path = ws_config_path;
                blocking::unblock(move || MayWorkspace::new(sandbox_dir, cwd, ws_path))
                    .await
                    .map(Some)
                    .map_err(MayAgentError::from)
            },
            async {
                if let Some(names) = cached_secret_names {
                    return Ok(names);
                }
                let store = crate::secrets::SecretStore::new(&self.may_dir);
                let cfg = input.may_config.clone();
                let sid = self.session_id.as_str().to_string();
                let secrets = blocking::unblock(move || {
                    crate::secrets::Secrets::load_for_session(&store, &cfg, &sid)
                })
                .await?;
                Ok::<_, MayAgentError>(secrets.names().into_iter().map(str::to_string).collect())
            },
        )
        .await;

        if let Some(workspace) = workspace_res? {
            sync_grants_with_workspace(
                &self.grants,
                &workspace,
                &self.sandbox_dir,
                (!input.memory_off).then_some(self.memories_dir.as_path()),
                &self.skills_dir,
                &self.readonly_checkouts,
            );
            if !matches!(self.environment, AgentEnvironment::Container { .. }) {
                self.runtime_system_context
                    .set_workdirs(build_workspace_workdirs_context(&workspace));
            }
            self.workspace_sync_key = next_ws_key;
        }
        if let Some(parent_sandbox) = self.session_role.parent_sandbox_dir() {
            mirror_parent_grants(&self.grants, parent_sandbox, self.shared_grants.as_ref());
        }
        if workspace_changed || self.session_role.parent_sandbox_dir().is_some() {
            self.inner
                .set_restore_roots(crate::shell::shell_restore_roots(&self.shell));
        }

        let network_policy = input
            .may_config
            .preferences
            .network_policy
            .compile()
            .map_err(|error| MayAgentError::Sandbox(error.to_string()))?;
        self.permissions.set_network_policy(network_policy.clone());
        self.network_restricted = network_policy.as_ref().is_some_and(|policy| {
            policy.mode() == crate::network_policy::NetworkPolicyMode::Restricted
        });
        let secret_names = secrets_res?;
        if let Ok(Some(bytes)) = secrets_bytes_res {
            self.secret_names_cache = Some((bytes, secret_names.clone()));
        } else if matches!(secrets_bytes_res, Ok(None)) {
            self.secret_names_cache = None;
        }
        let secret_name_refs: Vec<&str> = secret_names.iter().map(String::as_str).collect();
        self.runtime_system_context.set_instruction_opt(
            tag::PERMISSIONS,
            Some(build_permissions(
                &self.environment,
                self.non_interactive,
                secret_name_refs,
                network_policy.as_ref(),
            )),
        );
        self.runtime_system_context.set_instruction_opt(
            tag::WORK,
            Some(build_work(
                &self.issue_backend,
                self.works_in_clone,
                !input.memory_off,
                self.non_interactive,
            )),
        );
        self.runtime_system_context.set_instruction_opt(
            tag::TIME,
            Some(build_time(
                &request_parameters,
                &input.may_config.time.user_timezone(),
                input.location,
            )),
        );
        self.runtime_system_context.set_instruction_opt(
            tag::LANGUAGES,
            build_languages(&input.may_config.language.languages()),
        );
        self.runtime_system_context.set_instruction_opt(
            tag::PROFILE_PERSONA,
            input.profile_persona.map(build_profile_persona),
        );
        self.runtime_system_context
            .set_memory_enabled(!input.memory_off);
        let profile_memories = (!input.memory_off)
            .then_some(input.profile_memories)
            .flatten()
            .and_then(build_profile_memories);
        self.runtime_system_context
            .set_profile_memories(profile_memories);
        let execution_mode_changed = self.execution_mode != input.execution_mode;
        self.execution_mode = input.execution_mode.clone();
        self.runtime_system_context
            .set_instruction_opt(tag::PLAN_MODE, build_plan_mode_context(input.plan_state));
        if self.session_role.is_sidekick() {
            self.runtime_system_context
                .set_instruction_opt(tag::ORCHESTRATOR_MODE, None);
            self.runtime_system_context
                .set_instruction_opt(tag::FUSION_MODE, Some(build_fusion_sidekick_context()));
        } else {
            self.runtime_system_context.set_instruction_opt(
                tag::ORCHESTRATOR_MODE,
                build_orchestrator_mode_context(&input.execution_mode),
            );
            self.runtime_system_context.set_instruction_opt(
                tag::FUSION_MODE,
                build_fusion_lead_context(&input.execution_mode),
            );
            if let Some(pair) = &self.fusion_pair {
                pair.set_execution_mode(input.execution_mode.clone());
            }
            if let Some(tracker) = &self.edit_tracker {
                tracker.set_enabled(input.execution_mode.is_fusion());
            }
            if execution_mode_changed {
                self.runtime_system_context.set_commands(build_commands(
                    &self.command_descriptions,
                    self.commands.command_sets(),
                ));
            }
        }

        self.sync_ssh_servers(input.ssh_servers);
        Ok(())
    }
    /// Synchronizes the session's active SSH servers with the live shell and
    /// `<environment>` context block without breaking the cached system prefix.
    pub fn sync_ssh_servers(&mut self, servers: &[crate::config::SshServerConfig]) {
        let sessions = self.shell.shell_sessions();
        let existing = sessions.ssh_servers();
        for current in &existing {
            let matches_desired = servers.iter().any(|desired| {
                desired.name.trim() == current.name && desired.target.trim() == current.target
            });
            if !matches_desired {
                let _ = sessions.remove_ssh_server(&current.name);
            }
        }
        let remaining = sessions.ssh_servers();
        for server in servers {
            if remaining
                .iter()
                .any(|current| current.name == server.name.trim())
            {
                continue;
            }
            if let Err(error) = sessions.add_ssh_server(
                SshServer {
                    name: server.name.clone(),
                    target: server.target.clone(),
                },
                self.tools.clone(),
            ) {
                tracing::warn!(ssh_server = %server.name, %error, "failed to add SSH server to shell");
            }
        }
        let environment_block = build_environment(
            &self.model_id,
            &self.environment,
            aither_models::lookup(self.model_id.as_str()),
            servers.to_vec(),
            self.non_interactive,
        );
        self.runtime_system_context
            .set_environment(environment_block);
        self.runtime_system_context
            .reconcile(self.inner.context_mut());
    }
}

async fn read_optional_file(path: &Path) -> Result<Option<Vec<u8>>, std::io::Error> {
    match async_fs::read(path).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(askama::Template)]
#[template(path = "session_title_prompt.txt", escape = "none")]
struct SessionTitlePrompt<'a> {
    user: &'a str,
    assistant: &'a str,
}

#[derive(askama::Template)]
#[template(path = "tool_title_prompt.txt", escape = "none")]
struct ToolTitlePrompt<'a> {
    script: &'a str,
}

/// Generates a concise title for an unrecognised `terminal` script using the
/// configured `fast` model tier. Returns `None` if no fast model is available
/// or generation fails.
pub async fn generate_tool_title(
    providers: super::Providers<'_>,
    script: &str,
    redactor: &crate::secrets::SecretRedactor,
) -> Option<String> {
    use aither_core::LanguageModel;
    use aither_core::llm::{LLMRequest, Message};
    use askama::Template;
    use futures_lite::StreamExt;

    let selector = providers
        .tier(crate::config::ModelTier::Fast)
        .into_iter()
        .next()
        .or_else(|| providers.config().last_model.clone())?;
    let provider_id = selector.provider_id();
    let provider = providers.get(provider_id)?;

    let llm = super::provider::build_cloud_provider_from_instance(
        provider_id,
        &provider,
        selector.model_id(),
        redactor,
    )
    .await
    .ok()?;

    let truncated = truncate_at_char_boundary(script, 600);
    let prompt = ToolTitlePrompt { script: truncated }.render().ok()?;

    let request = LLMRequest::new(vec![Message::user(&prompt)]);
    let mut stream = std::pin::pin!(llm.respond(request));
    let mut title = String::new();

    while let Some(result) = stream.next().await {
        if let Ok(event) = result
            && let aither_core::llm::Event::Text(text) = event
        {
            title.push_str(&text);
        }
    }

    let first_line = title
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?
        .trim_matches('"')
        .trim_matches('\'')
        .trim_matches('`')
        .trim_end_matches('.')
        .trim();
    if first_line.is_empty() {
        None
    } else {
        Some(truncate_at_char_boundary(first_line, 96).to_string())
    }
}

/// Returns None if title generation fails.
pub async fn generate_session_title(
    providers: super::Providers<'_>,
    user_message: &str,
    assistant_response: &str,
    redactor: &crate::secrets::SecretRedactor,
) -> Option<String> {
    use aither_core::LanguageModel;
    use aither_core::llm::{LLMRequest, Message};
    use askama::Template;
    use futures_lite::StreamExt;

    // A fast model, else the model last chosen.
    let selector = providers
        .tier(crate::config::ModelTier::Fast)
        .into_iter()
        .next()
        .or_else(|| providers.config().last_model.clone())?;
    let provider_id = selector.provider_id();
    let provider = providers.get(provider_id)?;

    // Build the cloud provider
    let llm = super::provider::build_cloud_provider_from_instance(
        provider_id,
        &provider,
        selector.model_id(),
        redactor,
    )
    .await
    .ok()?;

    // Truncate messages for prompt
    let user_truncated = truncate_at_char_boundary(user_message, 200);
    let assistant_truncated = truncate_at_char_boundary(assistant_response, 300);

    let prompt = SessionTitlePrompt {
        user: user_truncated,
        assistant: assistant_truncated,
    }
    .render()
    .ok()?;

    let request = LLMRequest::new(vec![Message::user(&prompt)]);
    let mut stream = std::pin::pin!(llm.respond(request));
    let mut title = String::new();

    while let Some(result) = stream.next().await {
        if let Ok(event) = result
            && let aither_core::llm::Event::Text(text) = event
        {
            title.push_str(&text);
        }
    }

    let title = title.trim().to_string();
    if title.is_empty() {
        None
    } else {
        // Clean up title - remove quotes if present
        let title = title.trim_matches('"').trim_matches('\'').trim();
        Some(title.to_string())
    }
}

/// Rendered markdown of the context's active handoff, if any — the text
/// `AGENTS.md` links are extracted from.
fn handoff_markdown(context: &aither_agent::Context) -> Option<String> {
    context.handoff().map(|handoff| handoff.text().to_string())
}

fn truncate_at_char_boundary(input: &str, max_chars: usize) -> &str {
    input
        .char_indices()
        .nth(max_chars)
        .map_or(input, |(idx, _)| &input[..idx])
}

/// Session inputs synchronized onto a running [`MayAgent`] before each turn.
#[derive(Debug)]
pub struct TurnSyncInput<'a> {
    /// The session's configuration.
    pub may_config: &'a MayConfig,
    /// Cloud providers pushed to the session.
    pub pushed_providers: &'a crate::cloud::access::PushedProviders,
    /// The model id the turn runs under.
    pub current_model: &'a str,
    /// The reasoning effort the session configured.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// The model's context window, when known.
    pub model_context_window: Option<u32>,
    /// The provider attempt count of the turn.
    pub provider_attempt: usize,
    /// The active profile's id.
    pub profile_id: Option<&'a str>,
    /// The active profile's persona text.
    pub profile_persona: Option<&'a str>,
    /// The active profile's remembered notes.
    pub profile_memories: Option<&'a crate::memory::ProfileMemories>,
    /// `true` when profile memory is disabled for the turn.
    pub memory_off: bool,
    /// The session's plan state.
    pub plan_state: SessionPlanState,
    /// The session's execution mode.
    pub execution_mode: crate::session::ExecutionMode,
    /// The session's resolved location.
    pub location: Option<&'a crate::location::LocationInfo>,
    /// The session's working directory.
    pub cwd: &'a Path,
    /// The session's configured SSH servers.
    pub ssh_servers: &'a [crate::config::SshServerConfig],
}

async fn load_skill_registry(skills_dir: &Path) -> Option<Arc<aither_skills::SkillRegistry>> {
    if async_fs::metadata(skills_dir).await.is_err() {
        return None;
    }
    let loader = aither_skills::SkillLoader::new().add_path(skills_dir);
    let mut registry = aither_skills::SkillRegistry::new();
    match registry.load_from(&loader).await {
        Ok(_) => Some(Arc::new(registry)),
        Err(error) => {
            tracing::warn!(
                skills_dir = %skills_dir.display(),
                %error,
                "failed to load skill registry for post-compaction restoration"
            );
            None
        }
    }
}

fn profile_skills_dir(may_dir: &Path, profile_id: Option<&str>) -> PathBuf {
    let home = crate::session::MayHomePaths::new(may_dir.to_path_buf());
    profile_id.map_or_else(
        || home.skills_dir(),
        |id| home.profile_home(id).skills_dir(),
    )
}

fn sync_grants_with_workspace(
    grants: &Grants,
    workspace: &MayWorkspace,
    sandbox_dir: &Path,
    memories_dir: Option<&Path>,
    skills_dir: &Path,
    readonly_checkouts: &[PathBuf],
) {
    let mut desired_writable: std::collections::HashSet<PathBuf> = workspace
        .writable_dirs()
        .into_iter()
        .filter(|path| path.as_path() != sandbox_dir)
        .cloned()
        .collect();
    if let Some(memories_dir) = memories_dir {
        desired_writable.insert(memories_dir.to_path_buf());
    }

    let mut desired_readable: std::collections::HashSet<PathBuf> = workspace
        .readable_dirs()
        .into_iter()
        .filter(|path| path.as_path() != sandbox_dir)
        .cloned()
        .collect();
    desired_readable.insert(skills_dir.to_path_buf());
    for checkout in readonly_checkouts {
        desired_readable.insert(checkout.clone());
    }
    desired_readable.retain(|path| !desired_writable.contains(path));

    let current = grants.snapshot();
    for path in &current.writable {
        if !desired_writable.contains(path) {
            grants.revoke(path);
        }
    }
    for path in &current.readable {
        if !desired_readable.contains(path) && !desired_writable.contains(path) {
            grants.revoke(path);
        }
    }
    for path in &desired_readable {
        grants.add_readable(path);
    }
    for path in &desired_writable {
        grants.add_writable(path);
    }
}

/// Adds the blocks that depend on the session's profile and environment to
/// `runtime_system_context`, and returns the browser section.
fn apply_runtime_context(
    mut runtime_system_context: RuntimeSystemContext,
    config: &MayAgentConfig,
    workspace: &MayWorkspace,
) -> (RuntimeSystemContext, String) {
    if let Some(persona) = config.profile_persona.as_deref() {
        runtime_system_context = runtime_system_context
            .with_instruction(tag::PROFILE_PERSONA, build_profile_persona(persona));
    }

    if !config.memory_off {
        runtime_system_context = runtime_system_context.with_profile_memories(
            config
                .profile_memories
                .as_ref()
                .and_then(build_profile_memories),
        );
    }

    if let Some(plan_mode) = build_plan_mode_context(config.plan_state) {
        runtime_system_context = runtime_system_context.with_instruction(tag::PLAN_MODE, plan_mode);
    }

    if config.session_role.is_sidekick() {
        runtime_system_context = runtime_system_context
            .with_instruction(tag::FUSION_MODE, build_fusion_sidekick_context());
    } else {
        if let Some(orchestrator_mode) = build_orchestrator_mode_context(&config.execution_mode) {
            runtime_system_context =
                runtime_system_context.with_instruction(tag::ORCHESTRATOR_MODE, orchestrator_mode);
        }
        if let Some(fusion_mode) = build_fusion_lead_context(&config.execution_mode) {
            runtime_system_context =
                runtime_system_context.with_instruction(tag::FUSION_MODE, fusion_mode);
        }
    }

    let browser_enabled = config.browser_broker.is_some()
        || matches!(
            config.environment,
            AgentEnvironment::Container {
                browser_cdp_endpoint: Some(_),
                ..
            }
        );
    let mut browser_cdp_endpoint = None;

    // Environment-specific configuration
    match &config.environment {
        AgentEnvironment::Container {
            browser_cdp_endpoint: cdp_endpoint,
            ..
        } => {
            browser_cdp_endpoint.clone_from(cdp_endpoint);
        }
        AgentEnvironment::Local => {
            runtime_system_context =
                runtime_system_context.with_workdirs(build_workspace_workdirs_context(workspace));
        }
    }

    let browser = build_browser_context(
        browser_enabled,
        browser_cdp_endpoint.as_deref(),
        config.non_interactive,
    );
    (runtime_system_context, browser)
}
