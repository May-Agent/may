use std::path::PathBuf;
use std::sync::Arc;

use aither_core::LanguageModel;
use aither_core::llm::{Tool, model::Parameters, tool::ToolDefinition};
use askama::Template;
use executor_core::DefaultExecutor;

use crate::agent::ask_user_tool::{AskUserTool, WithdrawAskUserTool};
use crate::agent::browser_tool::{BrowserBroker, BrowserTool};
use crate::agent::explore_tool::{ExploreArgs, ExploreTool};
use crate::agent::imagine::ImagineTool;
use crate::agent::issue_tool::{IssueChangeNotifier, IssueTool, SubagentIssueTool};
use crate::agent::pr_tool::{PrArgs, PrCommand};
use crate::agent::register_tool::{RegisterBroker, RegisterTool, Skills};
use crate::agent::repo_tool::{RepoContext, RepoTool, SubagentRepoTool};
use crate::agent::session_tool::SessionTool;
use crate::agent::subagent_tracker::SubagentTracker;
use crate::agent::task_tool::{TaskBroker, TaskRuntimeKind, TaskTool};
use crate::agent::webfetch_tool::MayWebFetch;
use crate::agent::{ImageGeneratorConfig, ModelSlot};
use crate::code_search::CodeSearchTool;
use crate::ipc::ask::AskCommand;
use crate::ipc::{CommandRegistryBuilder, schema_to_help};
use crate::issue::provenance::IssueProvenance;
use crate::issue::search::IssueSearch;
use crate::mcp::load_active_mcp_connections;
use crate::repo_search::indexer::SearchIndexer;
use crate::repo_search::{RepoSearch, RepoSearchCollections};
use crate::subagent::{
    ExternalAgents, SubagentArgs, SubagentCommand, SubagentService, SubagentSettings, TierModels,
};
use crate::workspace_request::{RequestWorkspaceTool, WorkspaceRequestBroker};

/// Configuration for the `imagine` (image generation) IPC command.
#[derive(Debug, Clone)]
pub struct ImagineCommandConfig {
    /// Generator settings; `None` disables the command.
    pub generator: Option<ImageGeneratorConfig>,
    /// Directory generated artifacts are written to.
    pub artifacts_dir: PathBuf,
}

/// What the `subagent` command needs of the host to build its agents like
/// the main agent's.
#[derive(Debug, Clone)]
pub struct SubagentAssembly {
    /// The tools every agent of the session registers: a fork presents the
    /// definitions of the main agent's request, so both register them
    /// through it.
    pub toolkit: crate::shell::ShellToolkit,
    /// The cache lifetime a subagent's context runs with.
    pub cache_lifetime: aither_agent::context::CacheLifetime,
    /// Cache keep-alives, for a provider whose cache is short enough to go
    /// cold while a subagent waits.
    pub keep_alive: Option<crate::subagent::KeepAlive>,
    /// The instruction blocks, besides its definition's prompt, every
    /// subagent's context starts with.
    pub instructions: Vec<String>,
    /// Shared native OCR runtime for subagents launched in this session.
    pub vision_ocr: crate::vision_ocr::VisionOcr,
    /// The session's permission handler: a read-only subagent's shell is
    /// given its confined variant.
    pub permissions: crate::terminal_permission_handler::TerminalPermissionHandler,
    /// Shared hashline `edit`-bypass notice store for writable subagents when
    /// `[experimental] hashline` is enabled.
    pub edit_bypass_notices: Option<crate::command_policy::EditBypassNotices>,
}

/// Dependencies every shared terminal IPC command needs from the host runtime.
#[derive(Debug, Clone)]
pub struct SharedTerminalCommandConfig<LLM> {
    /// LLM handle used by commands that need a model.
    pub llm: LLM,
    /// Tier override for `ask --model flagship`; falls back to `llm`.
    pub ask_flagship: Option<ModelSlot<LLM>>,
    /// Tier override for `ask --model balanced`; falls back to `llm`.
    pub ask_balanced: Option<ModelSlot<LLM>>,
    /// Tier override for `ask --model fast` (the default tier); falls back to `llm`.
    pub ask_fast: Option<ModelSlot<LLM>>,
    /// Session the commands run on behalf of.
    pub session_id: String,
    /// `~/.may` data directory.
    pub may_dir: PathBuf,
    /// Session sandbox working directory.
    pub sandbox_dir: PathBuf,
    /// Host directory the session works in; `search` defaults to its worktree.
    pub cwd: PathBuf,
    /// History database, which records the worktrees `search` is used in.
    pub db: crate::db::ChatDb,
    /// Runtime that holds the session's open `ask_user` questions and
    /// publishes its UI events (`issue` writes among them), when the session
    /// has one.
    pub ask_user: Option<Arc<crate::session::SessionRuntimeService>>,
    /// Image-generation config, when enabled.
    pub imagine: Option<ImagineCommandConfig>,
    /// Task runtime backing the `task` command.
    pub task_runtime: TaskRuntimeKind,
    /// Broker for scheduled-task commands.
    pub task_broker: Option<TaskBroker>,
    /// Broker for `tunnel` registrations.
    pub tunnel_broker: Option<crate::agent::tunnel_tool::TunnelBroker>,
    /// Broker for `browser` commands.
    pub browser_broker: Option<BrowserBroker>,
    /// Broker for skill registration.
    pub register_skills_broker: Option<RegisterBroker>,
    /// Broker for workspace-access requests.
    pub workspace_request_broker: Option<WorkspaceRequestBroker>,
    /// What the `subagent` command builds its agents from.
    pub subagents: SubagentAssembly,
    /// The requests subagents put to the agent that launched them: the
    /// session's permission handler parks them here and the `subagent`
    /// command watches and answers them.
    pub child_approvals: crate::subagent::ChildApprovals,
    /// Request parameters the agent will run with. Provider-hosted URL fetch
    /// (`Parameters::hosted_web_fetch`) suppresses the redundant `webfetch`
    /// command. Search is always provider-hosted; there is no `websearch`
    /// command.
    pub request_parameters: Parameters,
    /// Tracker the `subagent` command reports each invocation to — the host
    /// UI reads live per-run stats off it.
    pub subagent_tracker: SubagentTracker,
    /// Issue store for the `issue` command, resolved from the session
    /// workspace and its per-project configuration.
    pub issue_store: crate::issue::ResolvedIssueStore,
    /// The main agent's `tasks.md` inbox: `issue`, `pr`, `ask_user` and
    /// `subagent` record the state changes its rows track on it.
    pub task_events: crate::harness::working_document::WorkEvents,
    /// Asks the user before an issue, PR or comment is published, when the
    /// session can ask; `None` publishes without asking.
    pub publish_gate: Option<crate::agent::publish_approval::PublishGate>,
    /// Live May configuration read during outbound publish review for
    /// configured provider API keys and remote access settings.
    pub live_config: Option<Arc<arc_swap::ArcSwap<crate::config::MayConfig>>>,
    /// Per-project workspace config — `pr` reads `[[projects]] checks` off it.
    pub workspace_config: crate::workspace::WorkspaceConfig,
    /// Discovery and messaging between main agents, when the session has a
    /// persistent queue to deliver through.
    pub agent_messaging: Option<crate::agent_link::AgentMessaging>,
    /// The session's language guard: `ask_user`, `issue`, `pr` and `agent`
    /// refuse text outside the languages it enforces.
    pub languages: Option<crate::harness::language::LanguageGuard>,
    /// Connected ACP agents, registered as subagent types; `None` outside
    /// the daemon.
    pub acp: Option<crate::agent::acp_subagent::AcpAgents>,
    /// The session's prompt queue: a running subagent's `send_message`
    /// reaches the main agent through it; `None` leaves the command unable
    /// to deliver.
    pub session_prompts: Option<crate::task_wake::SessionPrompts>,
    /// The host git whose configuration is the user's: it names the identity
    /// and key commits in the sandbox are signed with, and runs every host
    /// git `pr` needs.
    pub git: crate::host_git::HostGit,
    /// The shell's live `timeout_cap`, which bounds what `pr` runs in a clone.
    pub timeout_cap: aither_sandbox::LiveDuration,
    /// Lines a `tasks.md` may hold, the main agent's and every subagent's.
    pub tasks_line_limit: crate::tasks_md::schema::LineLimit,
    /// Daemon handles for the `computer` command — present when the
    /// session may own a virtual desktop (macOS, local environment).
    #[cfg(target_os = "macos")]
    pub computer: Option<crate::agent::computer_tool::ComputerHandles>,
    /// The rules this session imports, for a session `/import-claude` or
    /// `/import-codex` opened: it alone gets `global-rules`.
    pub rules_import: Option<crate::rules_import::RulesImport>,
    /// Builds a model for an explicit `provider::model` selector, serving
    /// `subagent --model` and `model = "..."` definitions; `None` refuses
    /// both.
    pub subagent_models: Option<crate::subagent::SubagentModelResolver<LLM>>,
    /// What the `models` command lists; `None` leaves `models`
    /// unregistered.
    pub model_listing: Option<crate::agent::models_tool::ModelListing>,
    /// Handles every session of the host shares.
    pub services: SharedServices,
    /// Whether this session is a normal user-facing session or a hidden Fusion companion.
    pub session_role: crate::fusion::SessionRole,
    /// Session-scoped registry of open `tui` PTY sessions reused across
    /// main-agent rebuilds; `None` starts a fresh registry.
    pub tui_registry: Option<crate::agent::tui_tool::TuiRegistry>,
    /// Whether this session is non-interactive (`may "<prompt>"`): interactive
    /// prompt commands (`ask_user`, `withdraw_ask_user`, `request_workspace`,
    /// `register-skills`) and verbose inline usages (`subagent`, `explore`)
    /// are omitted from registration or prompt usage blocks.
    pub non_interactive: bool,
    /// Whether outbound network is blocked (restricted policy), so network-only
    /// commands such as `webfetch` are omitted.
    pub network_restricted: bool,
}

/// Handles the host owns once and every session's commands share: cloning
/// shares them.
#[derive(Debug, Clone)]
pub struct SharedServices {
    /// The repo-search daemon handle.
    pub repo_search: RepoSearch,
    /// The per-repository locks serializing `pr` lands.
    pub land_locks: crate::pr::LandLocks,
    /// Daemon-held per-repo default-branch checkouts.
    pub checkouts: crate::repo_clone::DaemonCheckouts,
    /// The forge authenticator `pr` pushes and GitHub calls read; the daemon
    /// keeps it in step with its live config.
    pub forge_auth: crate::forge::LiveForgeAuth,
    /// Working directories granted signing: a subagent space provisioned a
    /// working copy and signer is granted here, and `sign-commit` checks
    /// a subagent's working directory against the same set.
    pub signer_roots: crate::commit_signing::SignerRoots,
    /// Host-brokered structured DAP debugging service shared across all sessions.
    pub debug: crate::debug::DebugBroker,
    /// Optional daemon-hosted swarm coordination service.
    swarm: Arc<arc_swap::ArcSwapOption<crate::swarm::SwarmService>>,
    /// Optional daemon-hosted Fusion service (pair state, write leases, `sidekick` executor).
    fusion: Arc<arc_swap::ArcSwapOption<crate::fusion::FusionService>>,
    /// Optional daemon-hosted Truman mode service routing subject tool calls to simulators.
    truman: Arc<arc_swap::ArcSwapOption<crate::truman::TrumanService>>,
    /// Optional daemon-hosted May Bot approval router for supervised sessions.
    bot_approvals: Arc<arc_swap::ArcSwapOption<crate::bot::BotApprovalRouter>>,
    /// Cached host identity (`scutil`/`tailscale`) keyed by configured tailscale
    /// binary so agent builds reuse it instead of spawning probes per session.
    local_env: Arc<
        arc_swap::ArcSwapOption<(
            Option<String>,
            crate::harness::publish_review::LocalEnvironment,
        )>,
    >,
}

impl SharedServices {
    /// Fresh handles over the May home `may_dir`.
    #[must_use]
    pub fn new(may_dir: &std::path::Path) -> Self {
        Self {
            repo_search: RepoSearch::new(may_dir),
            land_locks: crate::pr::LandLocks::default(),
            checkouts: crate::repo_clone::DaemonCheckouts::new(
                crate::session::MayHomePaths::new(may_dir.to_path_buf()).checkouts_dir(),
            ),
            forge_auth: crate::forge::LiveForgeAuth::default(),
            signer_roots: crate::commit_signing::SignerRoots::default(),
            debug: crate::debug::DebugBroker::new(),
            swarm: Arc::new(arc_swap::ArcSwapOption::empty()),
            fusion: Arc::new(arc_swap::ArcSwapOption::empty()),
            truman: Arc::new(arc_swap::ArcSwapOption::empty()),
            bot_approvals: Arc::new(arc_swap::ArcSwapOption::empty()),
            local_env: Arc::new(arc_swap::ArcSwapOption::empty()),
        }
    }

    /// The services with `forge_auth` — the daemon's live authenticator,
    /// which also authenticates the checkouts' HTTPS clones and fetches.
    #[must_use]
    pub fn with_forge_auth(self, forge_auth: crate::forge::LiveForgeAuth) -> Self {
        Self {
            checkouts: self.checkouts.with_forge_auth(forge_auth.clone()),
            forge_auth,
            ..self
        }
    }

    /// A copy without the session-coordination services: delegated workers
    /// share every ordinary handle but get no `sidekick`, `swarm`, `truman` or
    /// session-approval route (their own `DelegateAuthority` supplies it).
    /// The local-environment cache shares normally.
    #[must_use]
    pub fn for_delegate(&self) -> Self {
        Self {
            swarm: Arc::new(arc_swap::ArcSwapOption::empty()),
            fusion: Arc::new(arc_swap::ArcSwapOption::empty()),
            truman: Arc::new(arc_swap::ArcSwapOption::empty()),
            bot_approvals: Arc::new(arc_swap::ArcSwapOption::empty()),
            ..self.clone()
        }
    }

    /// Installs the daemon's live [`crate::swarm::SwarmService`].
    pub fn set_swarm(&self, swarm: crate::swarm::SwarmService) {
        self.swarm.store(Some(Arc::new(swarm)));
    }

    /// Returns the installed [`crate::swarm::SwarmService`], when hosted by the daemon.
    #[must_use]
    pub fn swarm(&self) -> Option<crate::swarm::SwarmService> {
        self.swarm.load_full().map(|arc| (*arc).clone())
    }

    /// Installs the daemon's live [`crate::fusion::FusionService`].
    pub fn set_fusion(&self, fusion: crate::fusion::FusionService) {
        self.fusion.store(Some(Arc::new(fusion)));
    }

    /// Returns the installed [`crate::fusion::FusionService`], when hosted by the daemon.
    #[must_use]
    pub fn fusion(&self) -> Option<crate::fusion::FusionService> {
        self.fusion.load_full().map(|arc| (*arc).clone())
    }

    /// Installs the daemon's live [`crate::truman::TrumanService`].
    pub fn set_truman(&self, truman: crate::truman::TrumanService) {
        self.truman.store(Some(Arc::new(truman)));
    }

    /// Returns the installed [`crate::truman::TrumanService`], when hosted by the daemon.
    #[must_use]
    pub fn truman(&self) -> Option<crate::truman::TrumanService> {
        self.truman.load_full().map(|arc| (*arc).clone())
    }

    /// Installs the daemon's live [`crate::bot::BotApprovalRouter`].
    pub fn set_bot_approvals(&self, router: crate::bot::BotApprovalRouter) {
        self.bot_approvals.store(Some(Arc::new(router)));
    }

    /// Returns the installed [`crate::bot::BotApprovalRouter`], when hosted by the daemon.
    #[must_use]
    pub fn bot_approvals(&self) -> Option<crate::bot::BotApprovalRouter> {
        self.bot_approvals.load_full().map(|arc| (*arc).clone())
    }

    /// Returns the host's [`LocalEnvironment`](crate::harness::publish_review::LocalEnvironment),
    /// detecting it once per configured `tailscale_binary`.
    pub async fn local_environment(
        &self,
        tailscale_binary: Option<&str>,
    ) -> crate::harness::publish_review::LocalEnvironment {
        if let Some(cached) = self.local_env.load_full()
            && cached.0.as_deref() == tailscale_binary
        {
            return cached.1.clone();
        }
        let detected =
            crate::harness::publish_review::LocalEnvironment::detect(tailscale_binary).await;
        self.local_env.store(Some(Arc::new((
            tailscale_binary.map(str::to_owned),
            detected.clone(),
        ))));
        detected
    }
}

/// A core command and the usage its `--help` prints.
///
/// Every session relies on a core command, so the system prompt carries its
/// usage and the model need not run `--help` first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreCommandUsage {
    /// The command's name.
    pub name: String,
    /// The text `<name> --help` prints.
    pub usage: String,
}

/// What [`register_shared_terminal_commands`] installed.
#[derive(Debug, Default)]
pub struct SharedTerminalCommands {
    /// `(name, short description)` pairs for every command registered by
    /// name, in registration order; the command table lists them ahead of the
    /// MCP connections' commands, which it reads from the connections.
    pub descriptions: Vec<(String, String)>,
    /// The core commands whose usage the system prompt carries, in prompt
    /// order.
    pub usages: Vec<CoreCommandUsage>,
    /// Where the main agent publishes its requests for the `subagent` command's
    /// `fork` kind; the main agent's builder must be given it.
    pub fork_source: aither_agent::ForkSource,
    /// Receives the main agent's shell, which the read-only forks answering
    /// side requests launch theirs from.
    pub fork_launcher: crate::agent_link::ForkLauncher,
    /// Earlier shells' job handles kept across main-agent rebuilds while
    /// retained pipeline stages remain within their retention window.
    pub prior_jobs: crate::agent::pipe_tool::PriorJobs,
    /// Session-scoped registry of open `tui` PTY sessions.
    pub tui_registry: crate::agent::tui_tool::TuiRegistry,
    /// Finalized registry slot bound once `CommandRegistryBuilder::build`
    /// completes so subagent shells derive scoped IPC bridges.
    pub registry_slot: crate::ipc::RegistrySlot,
}

/// Why the shared terminal commands could not be registered.
#[derive(Debug, thiserror::Error)]
pub enum TerminalCommandsError {
    /// An MCP connection failed to load.
    #[error(transparent)]
    Mcp(#[from] crate::mcp::McpConnectionLoadError),
    /// A connected ACP agent cannot be a subagent type.
    #[error(transparent)]
    Acp(#[from] crate::config::ConfigError),
    /// The sandbox's git configuration could not be written, so its commits
    /// would go out unsigned.
    #[error(transparent)]
    Signing(#[from] crate::commit_signing::SigningError),
    /// The session's pool of model-facing ids could not be built.
    #[error(transparent)]
    SessionIds(#[from] crate::db::ChatDbError),
}

/// Register every shared IPC command on the terminal tool's command registry,
/// and May's command policies on every script its terminals run.
///
/// # Errors
/// Returns the registry error when a command fails to register.
///
/// # Panics
/// The registered sandboxed `gh` panics if its compiled-in refusal template
/// fails to render.
pub async fn register_shared_terminal_commands<LLM>(
    builder: &mut CommandRegistryBuilder,
    config: SharedTerminalCommandConfig<LLM>,
) -> Result<SharedTerminalCommands, TerminalCommandsError>
where
    LLM: LanguageModel + Clone + Sync + 'static,
{
    let mut descriptions = Vec::new();
    let mut usages = Vec::new();
    let is_sidekick = config.session_role.is_sidekick();
    let repos_root = config
        .session_role
        .parent_sandbox_dir()
        .unwrap_or(&config.sandbox_dir)
        .to_path_buf();
    let repos_session_id = config
        .session_role
        .parent_session_id()
        .map_or_else(|| config.session_id.clone(), |id| id.as_str().to_string());

    if !config.request_parameters.hosted_web_fetch() && !config.network_restricted {
        register_tool_with_description(builder, &mut descriptions, MayWebFetch::new());
    }
    // The model of each tier; a tier nothing is configured for runs on the
    // session's model.
    let session_model = ModelSlot::new(config.llm.clone(), config.request_parameters.clone());
    let flagship = config.ask_flagship.unwrap_or_else(|| session_model.clone());
    let balanced = config.ask_balanced.unwrap_or_else(|| session_model.clone());
    let fast = config.ask_fast.unwrap_or_else(|| session_model.clone());
    let fast_llm = fast.llm.clone();
    let tailscale_bin = config
        .live_config
        .as_ref()
        .map(|cfg| cfg.load().remote_access.tailscale_binary.clone());
    let local_env = config
        .services
        .local_environment(tailscale_bin.as_deref())
        .await;
    let may_config = config.live_config.as_ref().map_or_else(
        || Arc::new(crate::config::MayConfig::default()),
        |live| live.load_full(),
    );
    let publish_review = crate::harness::publish_review::PublishReview::new(
        fast.clone(),
        config.may_dir.clone(),
        config.session_id.clone(),
        config.live_config.clone(),
        local_env,
    );
    let ask_command = AskCommand::new(fast_llm.clone())
        .with_parameters(fast.parameters.clone())
        .with_flagship(flagship.llm.clone(), flagship.parameters.clone())
        .with_balanced(balanced.llm.clone(), balanced.parameters.clone());
    register_tool_with_description(builder, &mut descriptions, ask_command);
    register_tool_with_description(
        builder,
        &mut descriptions,
        SessionTool::new(
            config.may_dir.clone(),
            config.session_id.clone(),
            Some(SearchIndexer::new(
                config.db.clone(),
                RepoSearchCollections::new(config.services.repo_search.clone()),
            )),
        ),
    );
    register_tool_with_description(
        builder,
        &mut descriptions,
        CodeSearchTool::new(
            config.services.repo_search.clone(),
            config.cwd.clone(),
            Some(config.db.clone()),
            Some(
                crate::repo_clone::SessionRepos::new(
                    &repos_root,
                    repos_session_id.clone(),
                    config.db.clone(),
                )
                .with_may_config(may_config.clone())
                .with_forge_auth(config.services.forge_auth.clone())
                .with_checkouts(config.services.checkouts.clone()),
            ),
            config.workspace_config.clone(),
        )
        .named(if may_config.experimental.edit_mode.uses_hashline() {
            "rag"
        } else {
            "search"
        })
        .with_checkouts(config.services.checkouts.clone()),
    );
    let issue_search = IssueSearch::new(
        config.db.clone(),
        RepoSearchCollections::new(config.services.repo_search.clone()),
    );
    let provenance = IssueProvenance::new(config.db.clone(), config.session_id.clone());
    let issue_tool = IssueTool::new(config.issue_store.clone(), provenance.clone())
        .with_search(issue_search.clone());
    let issue_targets = || {
        crate::issue::IssueTargets::new(
            config.db.clone(),
            config.cwd.clone(),
            crate::session::SessionPaths::new(config.sandbox_dir.clone()).workspace_config(),
            may_config.clone(),
            crate::issue::github::GitHubRest::new(crate::issue::github::ForgeTokenSource::new(
                config.services.forge_auth.clone(),
            )),
            config.services.forge_auth.clone(),
        )
    };
    let mut issue_tool = issue_tool
        .with_targets(issue_targets())
        .with_task_events(config.task_events.clone())
        .with_publish_review(publish_review.clone());
    if let Some(gate) = &config.publish_gate {
        issue_tool = issue_tool.with_publish_gate(gate.clone());
    }
    if let Some(guard) = &config.languages {
        issue_tool = issue_tool.with_languages(guard.clone());
    }
    if let Some(runtime) = config.ask_user.clone() {
        issue_tool =
            issue_tool.with_changes(IssueChangeNotifier::new(runtime, config.session_id.clone()));
    }
    let mut subagent_issue_tool = SubagentIssueTool::new(config.issue_store, provenance)
        .with_search(issue_search)
        .with_targets(issue_targets());
    if let Some(messaging) = &config.agent_messaging {
        let owners = crate::issue::owner::IssueOwners::new(messaging.directory.clone())
            .with_may_config(may_config.clone())
            .with_forge_auth(config.services.forge_auth.clone());
        issue_tool = issue_tool.with_owners(owners.clone());
        subagent_issue_tool = subagent_issue_tool.with_owners(owners);
    }
    if is_sidekick {
        describe_tool(&mut descriptions, &subagent_issue_tool);
        builder.configure_tool(subagent_issue_tool);
    } else {
        describe_tool(&mut descriptions, &issue_tool);
        builder.configure_role_tools(issue_tool, subagent_issue_tool);
    }
    // Issue and PR changes reach GitHub through `issue` and `pr` alone. The command exists
    // in sandboxed modes only, so an approved unsafe command resolves `gh` on
    // the host's PATH and runs the real program.
    builder.sandboxed_only(|sandboxed| {
        sandboxed.configure_raw_handler(
            "gh",
            "Refused in the sandbox; use `issue` or `pr`",
            |_call, _args| {
                Box::pin(async {
                    Err(GhRefused.render().expect("the gh refusal template renders"))
                })
            },
        );
        sandboxed.configure_raw_handler(
            "glab",
            "Refused in the sandbox; use `issue` or `pr`",
            |_call, _args| {
                Box::pin(async {
                    Err(GlabRefused
                        .render()
                        .expect("the glab refusal template renders"))
                })
            },
        );
    });

    // Commits made in the sandbox are signed by the harness on the host: the
    // sandbox's git configuration names this command as its signer. A
    // container's `HOME` is its mount of the sandbox directory, so the same
    // files serve it with the signer's in-container path. The command is
    // registered but never described: git calls it, the model never does.
    let signing = crate::commit_signing::CommitSigning::new(
        config.git.clone(),
        &config.may_dir,
        config.session_id.clone(),
    )
    .with_signing_roots(config.services.signer_roots.clone());
    let container_mount = matches!(config.task_runtime, TaskRuntimeKind::Container)
        .then(|| crate::container::lifecycle::workspace_mount(config.sandbox_dir.clone()));
    signing
        .install_sandbox_git(&config.sandbox_dir, container_mount.as_ref())
        .await?;
    builder.configure_tool(crate::commit_signing::SignCommitTool::new(signing.clone()));

    let pr_context = crate::pr::PrContext {
        db: Some(config.db.clone()),
        session_id: repos_session_id.clone(),
        session_root: repos_root.clone(),
        scratch_root: crate::session::MayHomePaths::new(config.may_dir.clone()).repo_staging_dir(),
        cwd: config.cwd.clone(),
        workspace_config: config.workspace_config.clone(),
        review: Some(publish_review),
        signing,
        github_api: crate::pr::PrContext::default_github_api(config.services.forge_auth.clone()),
        gitlab_api: None,
        forge_auth: config.services.forge_auth.clone(),
        land_locks: config.services.land_locks.clone(),
        checkouts: Some(config.services.checkouts.clone()),
        task_events: Some(config.task_events.clone()),
        publish: config.publish_gate.clone(),
        ci: config.ask_user.as_ref().map(|runtime| crate::pr::CiWatch {
            may_dir: config.may_dir.clone(),
            ui_events: runtime.ui_events(),
        }),
        ui_events: config.ask_user.as_ref().map(|runtime| runtime.ui_events()),
    };
    let ci_tool = crate::agent::ci_tool::CiTool::new(
        config.db.clone(),
        repos_session_id.clone(),
        config.may_dir.clone(),
        config.services.forge_auth.clone(),
    );
    describe_tool(&mut descriptions, &ci_tool);
    builder.configure_tool(ci_tool);
    if !is_sidekick {
        let mut pr_command = PrCommand::new(pr_context, config.timeout_cap.clone());
        if let Some(guard) = &config.languages {
            pr_command = pr_command.with_languages(guard.clone());
        }
        if let Some(swarm) = config.services.swarm() {
            pr_command = pr_command.with_swarm(swarm);
        }
        describe_arguments::<PrArgs>(&mut descriptions, "pr");
        // Built per terminal: git inside a session clone and the project checks
        // run on that terminal's sandbox.
        builder.configure_bound_tool("pr", move |binding| pr_command.for_terminal(binding));
    }

    let repo_context = RepoContext {
        cwd: config.cwd.clone(),
        session_root: repos_root,
        workspace_config: config.workspace_config.clone(),
        db: config.db.clone(),
        session_id: repos_session_id,
        scratch_root: crate::session::MayHomePaths::new(config.may_dir.clone()).repo_staging_dir(),
        host: config.git.clone(),
        may_config: may_config.clone(),
        checkouts: Some(config.services.checkouts.clone()),
        probe: crate::trust::ForgeProbes::new(
            crate::pr::PrContext::default_github_api(config.services.forge_auth.clone()),
            config.services.forge_auth.clone(),
        ),
        host_paths: !matches!(config.task_runtime, TaskRuntimeKind::Container),
    };
    let repo_tool = RepoTool::new(repo_context.clone());
    let subagent_repo_tool = SubagentRepoTool::new(repo_context);
    if is_sidekick {
        describe_tool(&mut descriptions, &subagent_repo_tool);
        builder.configure_tool(subagent_repo_tool);
    } else {
        describe_tool(&mut descriptions, &repo_tool);
        builder.configure_role_tools(repo_tool, subagent_repo_tool);
    }

    if !is_sidekick
        && !config.non_interactive
        && let Some(runtime) = config.ask_user
    {
        let mut ask_user = AskUserTool::new(runtime.clone(), config.session_id.clone())
            .with_task_events(config.task_events.clone())
            .with_cards(config.subagent_tracker.cards().clone());
        if let Some(guard) = &config.languages {
            ask_user = ask_user.with_languages(guard.clone());
        }
        describe_tool(&mut descriptions, &ask_user);
        usages.push(CoreCommandUsage {
            name: ask_user.name().to_string(),
            usage: tool_usage(&ask_user),
        });
        // The user's answers are decisions the summary must not paraphrase.
        builder.kept_through_compaction(|kept| {
            kept.main_only(|reserved| reserved.configure_tool(ask_user));
        });
        let withdraw = WithdrawAskUserTool::new(runtime, config.session_id.clone())
            .with_task_events(config.task_events.clone());
        describe_tool(&mut descriptions, &withdraw);
        usages.push(CoreCommandUsage {
            name: withdraw.name().to_string(),
            usage: tool_usage(&withdraw),
        });
        builder.main_only(|reserved| reserved.configure_tool(withdraw));
    }

    if !is_sidekick && let Some(import) = config.rules_import {
        let global_rules = crate::rules_import::GlobalRulesTool::new(
            import,
            config.session_id.clone(),
            config.db.clone(),
        );
        describe_tool(&mut descriptions, &global_rules);
        builder.main_only(|reserved| reserved.configure_tool(global_rules));
    }

    #[cfg(target_os = "macos")]
    if let Some(handles) = config.computer {
        register_tool_with_description(
            builder,
            &mut descriptions,
            crate::agent::computer_tool::ComputerTool::new(config.session_id.clone(), handles),
        );
    }

    let fork_launcher = crate::agent_link::ForkLauncher::default();
    if !is_sidekick && let Some(messaging) = config.agent_messaging {
        let mut btw =
            crate::agent_link::BtwCommand::new(messaging.clone(), config.session_id.clone())
                .with_fork_launcher(fork_launcher.clone());
        if let Some(guard) = &config.languages {
            btw = btw.with_languages(guard.clone());
        }
        describe_arguments::<crate::agent_link::BtwArgs>(&mut descriptions, "btw");
        usages.push(CoreCommandUsage {
            name: "btw".to_string(),
            usage: arguments_usage::<crate::agent_link::BtwArgs>(),
        });
        // Bound per call: the fork answering a question launches its shell
        // from the asking agent's.
        builder.main_only(|reserved| {
            reserved.configure_bound_tool("btw", move |binding| btw.bind(binding));
        });
        let mut agent = crate::agent_link::AgentTool::new(messaging, config.session_id.clone());
        if let Some(guard) = &config.languages {
            agent = agent.with_languages(guard.clone());
        }
        describe_tool(&mut descriptions, &agent);
        usages.push(CoreCommandUsage {
            name: "agent".to_string(),
            usage: tool_usage(&agent),
        });
        builder.main_only(|reserved| reserved.configure_tool(agent));

        if let Some(swarm) = config.services.swarm() {
            let mut board = crate::swarm::tool_for_session(swarm, config.session_id.clone());
            if let Some(guard) = &config.languages {
                board = board.with_languages(guard.clone());
            }
            let set = crate::swarm::BoardCommandSet::new(board);
            builder.main_only(|reserved| reserved.command_set(set));
        }
    }

    if let Some(imagine) = config.imagine {
        register_tool_with_description(
            builder,
            &mut descriptions,
            ImagineTool {
                generator: imagine.generator,
                artifacts_dir: imagine.artifacts_dir,
                ids: config
                    .db
                    .session_ids(&config.session_id)
                    .await?
                    .allocator()
                    .clone(),
            },
        );
    }

    if !is_sidekick && let Some(task_broker) = config.task_broker {
        // A task belongs to the session's main agent: the prompt its runs
        // inject wakes that agent, so a subagent cannot create one.
        let task = TaskTool::new(
            config.session_id.clone(),
            config.task_runtime,
            Some(task_broker),
        );
        describe_tool(&mut descriptions, &task);
        builder.main_only(|reserved| reserved.configure_tool(task));
    }

    let prior_jobs = crate::agent::pipe_tool::PriorJobs::default();
    describe_arguments::<crate::agent::pipe_tool::PipeArgs>(&mut descriptions, "pipe");
    {
        let prior_jobs = prior_jobs.clone();
        builder.configure_bound_tool("pipe", move |binding| {
            crate::agent::pipe_tool::PipeTool::new(
                binding.shell.cloned(),
                binding.role(),
                prior_jobs.clone(),
            )
        });
    }

    let tui_registry = config.tui_registry.unwrap_or_default();
    describe_arguments::<crate::agent::tui_tool::TuiArgs>(&mut descriptions, "tui");
    {
        let tui_registry = tui_registry.clone();
        let timeout_cap = config.timeout_cap.clone();
        builder.configure_bound_image_tool("tui", move |binding| {
            crate::agent::tui_tool::TuiTool::new(
                binding.shell.cloned(),
                binding.launch.clone(),
                tui_registry.clone(),
                timeout_cap.clone(),
            )
        });
    }

    if !is_sidekick {
        describe_arguments::<crate::agent::serve_tool::ServeArgs>(&mut descriptions, "serve");
        let session_id = config.session_id.clone();
        let tunnel_broker = config.tunnel_broker.clone();
        builder.main_only(|reserved| {
            reserved.configure_bound_tool("serve", move |binding| {
                crate::agent::serve_tool::ServeTool::new(
                    binding.shell.cloned(),
                    session_id.clone(),
                    tunnel_broker.clone(),
                )
            });
        });
    }

    if !is_sidekick && let Some(tunnel_broker) = config.tunnel_broker {
        // A tunnel exposes the session to the outside: main-agent authority.
        builder.main_only(|reserved| {
            register_tool_with_description(
                reserved,
                &mut descriptions,
                crate::agent::tunnel_tool::TunnelTool::new(
                    config.session_id.clone(),
                    Some(tunnel_broker),
                ),
            );
        });
    }

    if let Some(browser_broker) = config.browser_broker {
        let tool = BrowserTool::new(config.session_id.clone(), Some(browser_broker))
            .with_sandbox_dir(config.sandbox_dir.clone());
        describe_tool(&mut descriptions, &tool);
        builder.configure_image_tool(tool);
    }

    if !is_sidekick
        && !config.non_interactive
        && let Some(register_skills_broker) = config.register_skills_broker
    {
        // Registering skills reshapes the session: main-agent authority.
        builder.main_only(|reserved| {
            register_tool_with_description(
                reserved,
                &mut descriptions,
                RegisterTool::<Skills>::new(
                    config.session_id.clone(),
                    Some(register_skills_broker),
                ),
            );
        });
    }

    if !is_sidekick
        && !config.non_interactive
        && let Some(workspace_request_broker) = config.workspace_request_broker
    {
        // A workspace request asks the user to widen the session's view of
        // the host: main-agent authority.
        let approval_pause = builder.approval_pause();
        builder.main_only(|reserved| {
            register_tool_with_description(
                reserved,
                &mut descriptions,
                RequestWorkspaceTool::new(config.session_id.clone(), workspace_request_broker)
                    .with_approval_pause(approval_pause.clone()),
            );
        });
    }

    // A subagent runs on the model and configured effort of its tier; a fork
    // runs on the session's own slot so it stays on the main agent's prefix.
    let tiers = TierModels {
        session: session_model,
        advanced: flagship,
        balanced: balanced.clone(),
        fast: fast.clone(),
    };
    let fork_source = aither_agent::ForkSource::default();
    let externals = match &config.acp {
        Some(acp) => acp.externals()?,
        None => ExternalAgents::default(),
    };
    let SubagentAssembly {
        toolkit,
        cache_lifetime,
        keep_alive,
        instructions,
        vision_ocr,
        permissions,
        edit_bypass_notices,
    } = config.subagents;
    let subagent_definitions: std::collections::BTreeMap<
        String,
        crate::harness::subagent_file::SubagentDefinition,
    > = crate::bundle::Bundle::subagent_definitions()
        .into_iter()
        .map(|definition| (definition.name.clone(), definition))
        .collect();
    let read_only_subagents = crate::debug::tool::read_only_subagent_names(&subagent_definitions);

    describe_arguments::<aither_dap::DebugArgs>(&mut descriptions, "debug");
    {
        let debug_broker = config.services.debug.clone();
        let debug_session_id = config.session_id.clone();
        let debug_prompts = config.session_prompts.clone();
        let debug_prior_jobs = prior_jobs.clone();
        builder.configure_bound_tool("debug", move |binding| {
            crate::debug::MayDebugTool::for_binding(
                debug_broker.clone(),
                debug_session_id.clone(),
                binding,
                &read_only_subagents,
                debug_prompts.clone(),
                Some(debug_prior_jobs.clone()),
            )
        });
    }

    let registry_slot = crate::ipc::RegistrySlot::new();
    let subagent_service = SubagentService::new(SubagentSettings {
        tracker: config.subagent_tracker,
        approvals: config.child_approvals.clone(),
        tiers,
        models: config.subagent_models.clone(),
        definitions: subagent_definitions,
        base_dir: config.sandbox_dir.clone(),
        fork_source: fork_source.clone(),
        toolkit,
        read_only_permissions: permissions.for_read_only_subagent(),
        redactor: crate::secrets::SecretRedactor::for_session(
            &config.may_dir,
            config.session_id.as_str(),
        ),
        git: config.git.clone(),
        global_agents: Some(
            crate::session::MayHomePaths::new(config.may_dir.clone()).global_agents_md(),
        ),
        session_id: config.session_id.clone(),
        debug_broker: config.services.debug.clone(),
        languages: config.languages.clone(),
        externals,
        work: config.task_events.clone(),
        // Each subagent keeps its own `tasks.md` under the main agent's
        // schema and stop rule.
        document: Some(crate::tasks_md::schema::document_spec(
            &config.tasks_line_limit,
        )),
        continue_reminder: Some(crate::tasks_md::schema::continue_reminder()),
        instructions,
        cache_lifetime,
        keep_alive,
        call_images: Some(builder.call_images()),
        vision_ocr,
        registry: registry_slot.clone(),
        timeout_cap: config.timeout_cap.clone(),
        edit_bypass_notices,
        repo_search: Some(config.services.repo_search.clone()),
        indexed_search_command: if may_config.experimental.edit_mode.uses_hashline() {
            "rag"
        } else {
            "search"
        },
        session_cwd: Some(config.cwd.clone()),
    });
    if !is_sidekick {
        describe_arguments::<SubagentArgs>(&mut descriptions, "subagent");
        describe_arguments::<ExploreArgs>(&mut descriptions, "explore");
        if !config.non_interactive {
            usages.push(CoreCommandUsage {
                name: "subagent".to_string(),
                usage: arguments_usage::<SubagentArgs>(),
            });
            usages.push(CoreCommandUsage {
                name: "explore".to_string(),
                usage: arguments_usage::<ExploreArgs>(),
            });
        }
        // Built for the main agent's shell alone: a subagent has no `subagent`,
        // `explore`, or `sidekick` command.
        builder.main_exclusive(|main| {
            let explore_service = subagent_service.clone();
            main.configure_bound_usage_tool("subagent", move |binding| {
                SubagentCommand::new(subagent_service.clone(), binding.shell.cloned())
                    .with_launch(binding.launch.launch)
                    .with_cards()
            });
            main.configure_bound_usage_tool("explore", move |binding| {
                ExploreTool::new(
                    SubagentCommand::new(explore_service.clone(), binding.shell.cloned())
                        .with_launch(binding.launch.launch),
                )
            });
            if let Some(fusion) = config.services.fusion() {
                let sidekick = crate::fusion::SidekickTool::new(fusion, config.session_id.clone());
                main.command_set(crate::fusion::SidekickCommandSet::new(sidekick));
            }
        });

        if let Some(listing) = config.model_listing {
            // `subagent --model` is the main agent's choice; its catalog is too.
            let models = crate::agent::models_tool::ModelsTool::new(listing);
            describe_tool(&mut descriptions, &models);
            builder.main_only(|reserved| reserved.configure_tool(models));
        }
    }

    // A running subagent's line back to the main agent that launched it —
    // the main agent itself has no parent to message, so its call is
    // refused. Its description is the subagent prompt's, not this table's.
    builder.subagent_only(|reserved| {
        reserved.configure_tool(crate::subagent::SendMessageTool::new(
            config.session_prompts.clone(),
            config.session_id.clone(),
        ));
    });

    // An MCP server's tools are a command set: the registry reads its tool
    // list at every lookup, so a tool the server adds mid-session runs at
    // once, and the agent's command table announces it.
    for connection in load_active_mcp_connections(&DefaultExecutor, &config.may_dir).await? {
        builder.command_set(crate::mcp::McpCommands::new(connection));
    }

    usages.push(CoreCommandUsage {
        name: "tasks".to_string(),
        usage: crate::tasks_md::edit::usage(),
    });

    Ok(SharedTerminalCommands {
        descriptions,
        usages,
        fork_source,
        fork_launcher,
        prior_jobs,
        tui_registry,
        registry_slot,
    })
}

/// The usage `--help` prints for `tool`'s command: the text aither's registry
/// builds from the schema of the tool's own arguments.
fn tool_usage<T: Tool>(_tool: &T) -> String {
    arguments_usage::<T::Arguments>()
}

/// The usage `--help` prints for a command taking `A`.
fn arguments_usage<A: schemars::JsonSchema>() -> String {
    schema_to_help(&serde_json::to_value(schemars::schema_for!(A)).expect("a schema serializes"))
}

/// What the sandboxed `gh` command answers with.
#[derive(askama::Template)]
#[template(path = "gh_refused.txt", escape = "none")]
struct GhRefused;

/// What the sandboxed `glab` command answers with.
#[derive(askama::Template)]
#[template(path = "glab_refused.txt", escape = "none")]
struct GlabRefused;

fn register_tool_with_description<T>(
    builder: &mut CommandRegistryBuilder,
    descriptions: &mut Vec<(String, String)>,
    tool: T,
) where
    T: Tool + Send + Sync + 'static,
    T::Arguments: schemars::JsonSchema + serde::de::DeserializeOwned + Send + 'static,
{
    describe_tool(descriptions, &tool);
    builder.configure_tool(tool);
}

fn describe_tool<T>(descriptions: &mut Vec<(String, String)>, tool: &T)
where
    T: Tool,
    T::Arguments: schemars::JsonSchema + serde::de::DeserializeOwned,
{
    let definition = ToolDefinition::new(tool);
    descriptions.push((
        definition.name().to_string(),
        short_description(definition.description()),
    ));
}

/// Catalog entry for a terminal-bound command `name`, which has no instance
/// until a terminal binds it: its description is the rustdoc of its
/// arguments, as for any command.
fn describe_arguments<A: schemars::JsonSchema>(
    descriptions: &mut Vec<(String, String)>,
    name: &str,
) {
    let schema = schemars::schema_for!(A);
    let description = schema
        .get("description")
        .and_then(serde_json::Value::as_str)
        .expect("a command's arguments carry its description");
    descriptions.push((name.to_string(), short_description(description)));
}

/// The first sentence of `description` on one line, for the command catalog.
///
/// A sentence ends at a `.` followed by whitespace or the end of the text,
/// outside a code span, so `` `computer <action> ...` `` or a version
/// number does not cut it short.
pub fn short_description(description: &str) -> String {
    // Both markers are ASCII, so a byte scan finds them on char boundaries.
    let bytes = description.as_bytes();
    let mut in_code = false;
    let mut end = description.len();
    for (index, byte) in bytes.iter().enumerate() {
        match byte {
            b'`' => in_code = !in_code,
            b'.' if !in_code && bytes.get(index + 1).is_none_or(u8::is_ascii_whitespace) => {
                end = index;
                break;
            }
            _ => {}
        }
    }
    description[..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use std::fmt;

    use aither_core::LanguageModel;
    use aither_core::llm::{Event, LLMRequest, model::Profile as ModelProfile};
    use futures_lite::Stream;

    use super::*;
    use crate::test_support::{TestCommands, main_launch, subagent_launch};

    /// The subagent assembly of a session whose shell has default budgets.
    fn test_subagents() -> SubagentAssembly {
        SubagentAssembly {
            toolkit: crate::shell::ShellToolkit::of(
                &crate::shell::ShellBudgets::of(&crate::config::ShellSettings::default()),
                aither_sandbox::DescriptionPolicy::UnsandboxedOnly,
            ),
            cache_lifetime: aither_agent::context::CacheLifetime::Permanent,
            keep_alive: None,
            instructions: Vec::new(),
            vision_ocr: crate::vision_ocr::VisionOcr::new(),
            permissions: crate::terminal_permission_handler::TerminalPermissionHandler::for_agent(
                None, None, None,
            ),
            edit_bypass_notices: None,
        }
    }

    #[derive(Clone)]
    struct MockLlm;

    #[derive(Debug)]
    struct MockError;

    impl fmt::Display for MockError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("mock error")
        }
    }

    impl std::error::Error for MockError {}

    impl aither_core::llm::Classify for MockError {
        fn failure(&self) -> aither_core::llm::Failure {
            aither_core::llm::Failure::permanent()
        }
    }

    impl LanguageModel for MockLlm {
        type Error = MockError;

        fn respond(
            &self,
            _request: LLMRequest,
        ) -> impl Stream<Item = Result<Event, Self::Error>> + Send {
            futures_lite::stream::empty()
        }

        fn profile(
            &self,
        ) -> impl std::future::Future<Output = Result<ModelProfile, MockError>> + Send {
            std::future::ready(Ok(ModelProfile::new(
                "mock",
                "test",
                "mock-model",
                "mock model",
                100_000,
            )))
        }
    }

    async fn test_runtime(dir: &std::path::Path) -> Arc<crate::session::SessionRuntimeService> {
        let db = crate::db::ChatDb::open(&dir.join("runtime.db"))
            .await
            .expect("chat db should open");
        Arc::new(crate::session::SessionRuntimeService::new(
            db,
            crate::ui_event_bus::UiEventBus::new(),
            crate::session::MayHomePaths::new(dir.join("home")),
        ))
    }

    async fn test_db(dir: &std::path::Path) -> crate::db::ChatDb {
        crate::db::ChatDb::open(&dir.join("history.db"))
            .await
            .expect("chat db should open")
    }

    async fn test_issue_store(dir: &std::path::Path) -> crate::issue::ResolvedIssueStore {
        let db = crate::db::ChatDb::open(&dir.join("history.db"))
            .await
            .expect("chat db should open");
        crate::issue::ResolvedIssueStore::May(crate::issue::MayIssueStore::new(
            db,
            "test".to_string(),
        ))
    }

    #[tokio::test]
    async fn chat_specific_tools_are_terminal_commands_when_brokers_are_present() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session_dir = temp.path().join("sessions/session-1");
        let artifacts_dir = session_dir.join("artifacts");
        let ask_user_runtime = test_runtime(temp.path()).await;
        let mut builder = CommandRegistryBuilder::new();

        let descriptions = Box::pin(register_shared_terminal_commands(
            &mut builder,
            SharedTerminalCommandConfig {
                #[cfg(target_os = "macos")]
                computer: None,
                rules_import: None,
                subagent_models: None,
                model_listing: None,
                child_approvals: crate::subagent::ChildApprovals::new(),
                session_role: crate::fusion::SessionRole::Main,
                tui_registry: None,
                non_interactive: false,
                network_restricted: false,
                services: SharedServices::new(temp.path()),
                llm: MockLlm,
                ask_flagship: None,
                ask_balanced: None,
                ask_fast: None,
                session_id: "session-1".to_string(),
                may_dir: temp.path().to_path_buf(),
                sandbox_dir: session_dir.clone(),
                cwd: PathBuf::from("."),
                db: test_db(temp.path()).await,
                ask_user: Some(ask_user_runtime),
                imagine: Some(ImagineCommandConfig {
                    generator: None,
                    artifacts_dir,
                }),
                task_runtime: TaskRuntimeKind::Local,
                task_broker: None,
                tunnel_broker: None,
                browser_broker: None,
                register_skills_broker: None,
                workspace_request_broker: None,
                subagents: test_subagents(),
                subagent_tracker: SubagentTracker::default(),
                request_parameters: Parameters::default(),
                issue_store: test_issue_store(temp.path()).await,
                task_events: crate::harness::working_document::WorkEvents::new(),
                publish_gate: None,
                live_config: None,
                workspace_config: crate::workspace::WorkspaceConfig::default(),
                agent_messaging: None,
                languages: None,
                acp: None,
                session_prompts: None,
                git: crate::host_git::HostGit::from_file("/dev/null"),
                tasks_line_limit: crate::tasks_md::schema::LineLimit::default(),
                timeout_cap: crate::shell::ShellBudgets::of(
                    &crate::config::ShellSettings::default(),
                )
                .limits()
                .timeout_cap,
            },
        ))
        .await
        .expect("commands should register");
        let usages = descriptions.usages;
        let descriptions = descriptions.descriptions;

        let built = TestCommands::build(builder, session_dir.join("outputs")).await;
        let registry = built.registry();
        let launch = main_launch();
        assert!(registry.is_configured(&launch, "ask_user"));
        assert!(registry.is_configured(&launch, "imagine"));
        let names: Vec<_> = usages.iter().map(|usage| usage.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "ask_user",
                "withdraw_ask_user",
                "subagent",
                "explore",
                "tasks"
            ]
        );
        // `subagent` is bound to a terminal, which this registry lacks; its
        // usage comes from its tool's arguments the same way.
        assert_eq!(
            registry.help(&launch, "ask_user").as_deref(),
            Some(usages[0].usage.as_str()),
            "the prompt's usage of `ask_user` is what its --help prints"
        );
        let tasks_help =
            crate::tasks_md::edit::run(std::path::Path::new("unused"), &["--help".to_string()])
                .expect("tasks --help prints the usage");
        assert_eq!(usages[4].usage, tasks_help);
        assert!(
            descriptions
                .iter()
                .any(|(name, _description)| name == "ask_user")
        );
        assert!(
            descriptions
                .iter()
                .any(|(name, _description)| name == "imagine")
        );
    }

    #[tokio::test]
    async fn non_interactive_omits_ask_user_and_request_workspace() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session_dir = temp.path().join("sessions/session-1");
        let ask_user_runtime = test_runtime(temp.path()).await;
        let (workspace_broker, _queue) = crate::workspace_request::channel();
        let mut builder = CommandRegistryBuilder::new();

        let shared = Box::pin(register_shared_terminal_commands(
            &mut builder,
            SharedTerminalCommandConfig {
                #[cfg(target_os = "macos")]
                computer: None,
                rules_import: None,
                subagent_models: None,
                model_listing: None,
                child_approvals: crate::subagent::ChildApprovals::new(),
                session_role: crate::fusion::SessionRole::Main,
                tui_registry: None,
                non_interactive: true,
                network_restricted: false,
                services: SharedServices::new(temp.path()),
                llm: MockLlm,
                ask_flagship: None,
                ask_balanced: None,
                ask_fast: None,
                session_id: "session-1".to_string(),
                may_dir: temp.path().to_path_buf(),
                sandbox_dir: session_dir.clone(),
                cwd: PathBuf::from("."),
                db: test_db(temp.path()).await,
                ask_user: Some(ask_user_runtime),
                imagine: None,
                task_runtime: TaskRuntimeKind::Local,
                task_broker: None,
                tunnel_broker: None,
                browser_broker: None,
                register_skills_broker: None,
                workspace_request_broker: Some(workspace_broker),
                subagents: test_subagents(),
                subagent_tracker: SubagentTracker::default(),
                request_parameters: Parameters::default(),
                issue_store: test_issue_store(temp.path()).await,
                task_events: crate::harness::working_document::WorkEvents::new(),
                publish_gate: None,
                live_config: None,
                workspace_config: crate::workspace::WorkspaceConfig::default(),
                agent_messaging: None,
                languages: None,
                acp: None,
                session_prompts: None,
                git: crate::host_git::HostGit::from_file("/dev/null"),
                tasks_line_limit: crate::tasks_md::schema::LineLimit::default(),
                timeout_cap: crate::shell::ShellBudgets::of(
                    &crate::config::ShellSettings::default(),
                )
                .limits()
                .timeout_cap,
            },
        ))
        .await
        .expect("commands should register");

        let built = TestCommands::build(builder, session_dir.join("outputs")).await;
        let registry = built.registry();
        for omitted in ["ask_user", "withdraw_ask_user", "request_workspace"] {
            assert!(
                !registry.is_configured(&main_launch(), omitted),
                "{omitted}"
            );
            assert!(
                !shared.descriptions.iter().any(|(name, _)| name == omitted),
                "{omitted} should not appear in descriptions"
            );
            assert!(
                !shared.usages.iter().any(|usage| usage.name == omitted),
                "{omitted} should not appear in core usages"
            );
        }
    }

    #[tokio::test]
    async fn chat_specific_tools_are_absent_without_live_chat_brokers() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session_dir = temp.path().join("sessions/session-1");
        let mut builder = CommandRegistryBuilder::new();

        let descriptions = Box::pin(register_shared_terminal_commands(
            &mut builder,
            SharedTerminalCommandConfig {
                #[cfg(target_os = "macos")]
                computer: None,
                rules_import: None,
                subagent_models: None,
                model_listing: None,
                child_approvals: crate::subagent::ChildApprovals::new(),
                session_role: crate::fusion::SessionRole::Main,
                tui_registry: None,
                non_interactive: false,
                network_restricted: false,
                services: SharedServices::new(temp.path()),
                llm: MockLlm,
                ask_flagship: None,
                ask_balanced: None,
                ask_fast: None,
                session_id: "session-1".to_string(),
                may_dir: temp.path().to_path_buf(),
                sandbox_dir: session_dir.clone(),
                cwd: PathBuf::from("."),
                db: test_db(temp.path()).await,
                ask_user: None,
                imagine: None,
                task_runtime: TaskRuntimeKind::Local,
                task_broker: None,
                tunnel_broker: None,
                browser_broker: None,
                register_skills_broker: None,
                workspace_request_broker: None,
                subagents: test_subagents(),
                subagent_tracker: SubagentTracker::default(),
                request_parameters: Parameters::default(),
                issue_store: test_issue_store(temp.path()).await,
                task_events: crate::harness::working_document::WorkEvents::new(),
                publish_gate: None,
                live_config: None,
                workspace_config: crate::workspace::WorkspaceConfig::default(),
                agent_messaging: None,
                languages: None,
                acp: None,
                session_prompts: None,
                git: crate::host_git::HostGit::from_file("/dev/null"),
                tasks_line_limit: crate::tasks_md::schema::LineLimit::default(),
                timeout_cap: crate::shell::ShellBudgets::of(
                    &crate::config::ShellSettings::default(),
                )
                .limits()
                .timeout_cap,
            },
        ))
        .await
        .expect("commands should register")
        .descriptions;

        let built = TestCommands::build(builder, session_dir.join("outputs")).await;
        let registry = built.registry();
        assert!(!registry.is_configured(&main_launch(), "ask_user"));
        assert!(!registry.is_configured(&main_launch(), "imagine"));
        assert!(
            !descriptions
                .iter()
                .any(|(name, _description)| name == "ask_user")
        );
        assert!(
            !descriptions
                .iter()
                .any(|(name, _description)| name == "imagine")
        );
    }

    #[tokio::test]
    async fn websearch_is_never_registered_as_an_ipc_command() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session_dir = temp.path().join("sessions/session-1");
        let mut builder = CommandRegistryBuilder::new();

        let descriptions = Box::pin(register_shared_terminal_commands(
            &mut builder,
            SharedTerminalCommandConfig {
                #[cfg(target_os = "macos")]
                computer: None,
                rules_import: None,
                subagent_models: None,
                model_listing: None,
                child_approvals: crate::subagent::ChildApprovals::new(),
                session_role: crate::fusion::SessionRole::Main,
                tui_registry: None,
                non_interactive: false,
                network_restricted: false,
                services: SharedServices::new(temp.path()),
                llm: MockLlm,
                ask_flagship: None,
                ask_balanced: None,
                ask_fast: None,
                session_id: "session-1".to_string(),
                may_dir: temp.path().to_path_buf(),
                sandbox_dir: session_dir.clone(),
                cwd: PathBuf::from("."),
                db: test_db(temp.path()).await,
                ask_user: None,
                imagine: None,
                task_runtime: TaskRuntimeKind::Local,
                task_broker: None,
                tunnel_broker: None,
                browser_broker: None,
                register_skills_broker: None,
                workspace_request_broker: None,
                subagents: test_subagents(),
                subagent_tracker: SubagentTracker::default(),
                request_parameters: Parameters::default(),
                issue_store: test_issue_store(temp.path()).await,
                task_events: crate::harness::working_document::WorkEvents::new(),
                publish_gate: None,
                live_config: None,
                workspace_config: crate::workspace::WorkspaceConfig::default(),
                agent_messaging: None,
                languages: None,
                acp: None,
                session_prompts: None,
                git: crate::host_git::HostGit::from_file("/dev/null"),
                tasks_line_limit: crate::tasks_md::schema::LineLimit::default(),
                timeout_cap: crate::shell::ShellBudgets::of(
                    &crate::config::ShellSettings::default(),
                )
                .limits()
                .timeout_cap,
            },
        ))
        .await
        .expect("commands should register")
        .descriptions;

        let built = TestCommands::build(builder, session_dir.join("outputs")).await;
        let registry = built.registry();
        assert!(!registry.is_configured(&main_launch(), "websearch"));
        assert!(!descriptions.iter().any(|(name, _)| name == "websearch"));
        assert!(registry.is_configured(&main_launch(), "webfetch"));
    }

    #[tokio::test]
    async fn webfetch_is_suppressed_when_hosted_fetch_is_enabled() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session_dir = temp.path().join("sessions/session-1");
        let mut builder = CommandRegistryBuilder::new();

        let mut request_parameters = Parameters::default();
        request_parameters.native_tools.claude.web_fetch = true;

        let descriptions = Box::pin(register_shared_terminal_commands(
            &mut builder,
            SharedTerminalCommandConfig {
                #[cfg(target_os = "macos")]
                computer: None,
                rules_import: None,
                subagent_models: None,
                model_listing: None,
                child_approvals: crate::subagent::ChildApprovals::new(),
                session_role: crate::fusion::SessionRole::Main,
                tui_registry: None,
                non_interactive: false,
                network_restricted: false,
                services: SharedServices::new(temp.path()),
                llm: MockLlm,
                ask_flagship: None,
                ask_balanced: None,
                ask_fast: None,
                session_id: "session-1".to_string(),
                may_dir: temp.path().to_path_buf(),
                sandbox_dir: session_dir.clone(),
                cwd: PathBuf::from("."),
                db: test_db(temp.path()).await,
                ask_user: None,
                imagine: None,
                task_runtime: TaskRuntimeKind::Local,
                task_broker: None,
                tunnel_broker: None,
                browser_broker: None,
                register_skills_broker: None,
                workspace_request_broker: None,
                subagents: test_subagents(),
                subagent_tracker: SubagentTracker::default(),
                request_parameters,
                issue_store: test_issue_store(temp.path()).await,
                task_events: crate::harness::working_document::WorkEvents::new(),
                publish_gate: None,
                live_config: None,
                workspace_config: crate::workspace::WorkspaceConfig::default(),
                agent_messaging: None,
                languages: None,
                acp: None,
                session_prompts: None,
                git: crate::host_git::HostGit::from_file("/dev/null"),
                tasks_line_limit: crate::tasks_md::schema::LineLimit::default(),
                timeout_cap: crate::shell::ShellBudgets::of(
                    &crate::config::ShellSettings::default(),
                )
                .limits()
                .timeout_cap,
            },
        ))
        .await
        .expect("commands should register")
        .descriptions;

        let built = TestCommands::build(builder, session_dir.join("outputs")).await;
        assert!(!built.registry().is_configured(&main_launch(), "webfetch"));
        assert!(!descriptions.iter().any(|(name, _)| name == "webfetch"));
    }

    #[tokio::test]
    async fn a_subagent_registry_reads_issues_and_refuses_ask_user_and_issue_writes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session_dir = temp.path().join("sessions/session-1");
        let ask_user_runtime = test_runtime(temp.path()).await;
        let mut builder = CommandRegistryBuilder::new();
        Box::pin(register_shared_terminal_commands(
            &mut builder,
            SharedTerminalCommandConfig {
                #[cfg(target_os = "macos")]
                computer: None,
                rules_import: None,
                subagent_models: None,
                model_listing: None,
                child_approvals: crate::subagent::ChildApprovals::new(),
                session_role: crate::fusion::SessionRole::Main,
                tui_registry: None,
                non_interactive: false,
                network_restricted: false,
                services: SharedServices::new(temp.path()),
                llm: MockLlm,
                ask_flagship: None,
                ask_balanced: None,
                ask_fast: None,
                session_id: "session-1".to_string(),
                may_dir: temp.path().to_path_buf(),
                sandbox_dir: session_dir.clone(),
                cwd: PathBuf::from("."),
                db: test_db(temp.path()).await,
                ask_user: Some(ask_user_runtime.clone()),
                imagine: None,
                task_runtime: TaskRuntimeKind::Local,
                task_broker: None,
                tunnel_broker: None,
                browser_broker: None,
                register_skills_broker: None,
                workspace_request_broker: None,
                subagents: test_subagents(),
                subagent_tracker: SubagentTracker::default(),
                request_parameters: Parameters::default(),
                issue_store: test_issue_store(temp.path()).await,
                task_events: crate::harness::working_document::WorkEvents::new(),
                publish_gate: None,
                live_config: None,
                workspace_config: crate::workspace::WorkspaceConfig::default(),
                agent_messaging: None,
                languages: None,
                acp: None,
                session_prompts: None,
                git: crate::host_git::HostGit::from_file("/dev/null"),
                tasks_line_limit: crate::tasks_md::schema::LineLimit::default(),
                timeout_cap: crate::shell::ShellBudgets::of(
                    &crate::config::ShellSettings::default(),
                )
                .limits()
                .timeout_cap,
            },
        ))
        .await
        .expect("commands should register");
        let commands = TestCommands::build(builder, session_dir.join("outputs")).await;
        let registry = commands.registry();
        let (main, subagent) = (main_launch(), subagent_launch());

        // A subagent's terminal has no `subagent` command.
        assert!(registry.is_configured(&main, "subagent"));
        assert!(!registry.is_configured(&subagent, "subagent"));

        // The main agent creates an issue; the subagent can read it.
        let created = commands
            .call(&main, "issue", &["create", "bug", "seed"])
            .await;
        assert!(created.ok, "{created:?}");
        let viewed = commands.call(&subagent, "issue", &["view", "1"]).await;
        assert!(viewed.ok, "{viewed:?}");
        let listed = commands.call(&subagent, "issue", &["list"]).await;
        assert!(listed.ok, "{listed:?}");

        // Every write subcommand is refused from the subagent registry.
        for args in [
            vec!["create", "bug", "x"],
            vec!["edit", "1", "--title", "x"],
            vec!["comment", "1", "x"],
            vec!["close", "1"],
            vec!["label", "1", "--add", "bug"],
            vec!["blocked-by", "1", "--add", "2"],
            vec!["sub-issue", "1", "--add", "2"],
        ] {
            let refused = commands.call(&subagent, "issue", &args).await;
            assert!(!refused.ok, "{args:?}: {refused:?}");
            assert!(
                refused
                    .error
                    .as_deref()
                    .is_some_and(|text| text.contains("reserved for the main agent")),
                "{args:?}: {refused:?}"
            );
        }
        let issues = commands
            .call(&main, "issue", &["list", "--state", "all"])
            .await;
        assert!(issues.ok, "{issues:?}");

        // `ask_user` is refused to the subagent and stays available to the main agent.
        assert!(!registry.is_reserved(&main, "ask_user"));
        assert!(registry.is_reserved(&subagent, "ask_user"));
        let refused = commands
            .call(&subagent, "ask_user", &["--question", "q"])
            .await;
        assert!(!refused.ok, "{refused:?}");
        assert!(
            refused
                .error
                .as_deref()
                .is_some_and(|text| text.contains("reserved for the main agent")),
            "{refused:?}"
        );
        assert!(
            ask_user_runtime
                .db()
                .open_ask_user_questions("session-1")
                .await
                .expect("open questions load")
                .is_empty(),
            "the refused call must not reach the user"
        );
    }

    async fn agent_list(
        commands: &TestCommands,
        launch: &aither_sandbox::LaunchInfo,
    ) -> crate::ipc::CommandEnvelope {
        commands.call(launch, "agent", &["list"]).await
    }

    async fn agent_send(
        commands: &TestCommands,
        launch: &aither_sandbox::LaunchInfo,
    ) -> crate::ipc::CommandEnvelope {
        commands
            .call(launch, "agent", &["send", "peer-agent", "are you free?"])
            .await
    }

    #[tokio::test]
    async fn agent_list_and_send_are_refused_to_a_subagent_and_work_for_the_main_agent() {
        crate::test_support::install_global_executor();
        let temp = tempfile::tempdir().expect("tempdir");
        let session_dir = temp.path().join("sb");
        std::fs::create_dir_all(&session_dir).expect("sandbox dir");
        let issue_store = test_issue_store(temp.path()).await;
        let db = crate::db::ChatDb::open(&temp.path().join("history.db"))
            .await
            .expect("chat db should open");
        for (id, title) in [("main", "main-agent"), ("peer", "peer-agent")] {
            db.create_session(id, Some(title), None)
                .await
                .expect("session is created");
        }
        let runtime_service = std::sync::Arc::new(crate::session::SessionRuntimeService::new(
            db,
            crate::ui_event_bus::UiEventBus::new(),
            crate::session::MayHomePaths::new(temp.path().join("home")),
        ));
        // The peer is a second session the daemon sees; the wake callback
        // stands in for the daemon dispatching its queued message.
        let (woken_tx, woken) = async_channel::unbounded::<String>();
        let messaging = crate::agent_link::AgentMessaging {
            directory: crate::agent_link::AgentDirectory::new(
                runtime_service.clone(),
                temp.path().to_path_buf(),
                move |session_id| {
                    woken_tx
                        .try_send(session_id.to_string())
                        .expect("test keeps the receiver");
                },
            ),
            runtime_service: runtime_service.clone(),
            cache_lifetime: crate::agent_link::CacheLifetimes::new(|_| {
                crate::cache_lifetime::CacheLifetime::default()
            }),
            forks: crate::agent_link::ForkHosts::default(),
        };

        let mut builder = CommandRegistryBuilder::new();
        let shared = Box::pin(register_shared_terminal_commands(
            &mut builder,
            SharedTerminalCommandConfig {
                #[cfg(target_os = "macos")]
                computer: None,
                rules_import: None,
                subagent_models: None,
                model_listing: None,
                child_approvals: crate::subagent::ChildApprovals::new(),
                session_role: crate::fusion::SessionRole::Main,
                tui_registry: None,
                non_interactive: false,
                network_restricted: false,
                services: SharedServices::new(temp.path()),
                llm: MockLlm,
                ask_flagship: None,
                ask_balanced: None,
                ask_fast: None,
                session_id: "main".to_string(),
                may_dir: temp.path().to_path_buf(),
                sandbox_dir: session_dir.clone(),
                cwd: PathBuf::from("."),
                db: test_db(temp.path()).await,
                ask_user: Some(test_runtime(temp.path()).await),
                imagine: None,
                task_runtime: TaskRuntimeKind::Local,
                task_broker: None,
                tunnel_broker: None,
                browser_broker: None,
                register_skills_broker: None,
                workspace_request_broker: None,
                subagents: test_subagents(),
                subagent_tracker: SubagentTracker::default(),
                request_parameters: Parameters::default(),
                issue_store,
                task_events: crate::harness::working_document::WorkEvents::new(),
                publish_gate: None,
                live_config: None,
                workspace_config: crate::workspace::WorkspaceConfig::default(),
                agent_messaging: Some(messaging),
                languages: None,
                acp: None,
                session_prompts: None,
                git: crate::host_git::HostGit::from_file("/dev/null"),
                tasks_line_limit: crate::tasks_md::schema::LineLimit::default(),
                timeout_cap: crate::shell::ShellBudgets::of(
                    &crate::config::ShellSettings::default(),
                )
                .limits()
                .timeout_cap,
            },
        ))
        .await
        .expect("commands should register");
        let commands = TestCommands::build(builder, session_dir.join("outputs")).await;
        let registry = commands.registry();
        let (main, subagent) = (main_launch(), subagent_launch());

        // Every core command's prompt usage is what its --help prints; the
        // registry answers a bound command's help from its schema too.
        let names: Vec<_> = shared
            .usages
            .iter()
            .map(|usage| usage.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "ask_user",
                "withdraw_ask_user",
                "btw",
                "agent",
                "subagent",
                "explore",
                "tasks"
            ]
        );
        for core in &shared.usages {
            // `tasks` is an ordinary program, not a registry command.
            let help = if core.name == "tasks" {
                crate::tasks_md::edit::run(std::path::Path::new("unused"), &["--help".to_string()])
                    .ok()
            } else {
                registry.help(&main, &core.name)
            };
            assert_eq!(
                help.as_deref(),
                Some(core.usage.as_str()),
                "the prompt's usage of `{}` is what its --help prints",
                core.name
            );
        }

        assert!(!registry.is_reserved(&main, "agent"));
        assert!(registry.is_reserved(&subagent, "agent"));
        assert!(!registry.is_reserved(&main, "btw"));
        assert!(registry.is_reserved(&subagent, "btw"));
        for refused in [
            agent_list(&commands, &subagent).await,
            agent_send(&commands, &subagent).await,
        ] {
            assert!(!refused.ok, "{refused:?}");
            assert!(
                refused
                    .error
                    .as_deref()
                    .is_some_and(|text| text.contains("reserved for the main agent")),
                "{refused:?}"
            );
        }
        assert!(
            woken.is_empty(),
            "a refused send must not reach the recipient"
        );

        let listed = agent_list(&commands, &main).await;
        assert!(listed.ok, "{listed:?}");
        let Some(crate::ipc::CommandPayload::Text { content: text }) = listed.payload else {
            panic!("agent list returns text: {listed:?}");
        };
        assert!(text.contains("main-agent (you)"), "{text}");
        assert!(text.contains("peer-agent"), "{text}");

        let sent = agent_send(&commands, &main).await;
        assert!(sent.ok, "{sent:?}");
        tokio::time::timeout(std::time::Duration::from_secs(5), woken.recv())
            .await
            .expect("waited 5s for the peer to be woken by the main agent's send")
            .expect("wake channel stays open");
    }

    #[tokio::test]
    async fn task_is_a_main_agent_command_a_subagent_terminal_lacks() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session_dir = temp.path().join("sessions/session-1");
        let (task_broker, _queue) = crate::agent::task_tool::channel();
        let mut builder = CommandRegistryBuilder::new();

        Box::pin(register_shared_terminal_commands(
            &mut builder,
            SharedTerminalCommandConfig {
                #[cfg(target_os = "macos")]
                computer: None,
                rules_import: None,
                subagent_models: None,
                model_listing: None,
                child_approvals: crate::subagent::ChildApprovals::new(),
                session_role: crate::fusion::SessionRole::Main,
                tui_registry: None,
                non_interactive: false,
                network_restricted: false,
                services: SharedServices::new(temp.path()),
                llm: MockLlm,
                ask_flagship: None,
                ask_balanced: None,
                ask_fast: None,
                session_id: "session-1".to_string(),
                may_dir: temp.path().to_path_buf(),
                sandbox_dir: session_dir.clone(),
                cwd: PathBuf::from("."),
                db: test_db(temp.path()).await,
                ask_user: None,
                imagine: None,
                task_runtime: TaskRuntimeKind::Local,
                task_broker: Some(task_broker),
                tunnel_broker: None,
                browser_broker: None,
                register_skills_broker: None,
                workspace_request_broker: None,
                subagents: test_subagents(),
                subagent_tracker: SubagentTracker::default(),
                request_parameters: Parameters::default(),
                issue_store: test_issue_store(temp.path()).await,
                task_events: crate::harness::working_document::WorkEvents::new(),
                publish_gate: None,
                live_config: None,
                workspace_config: crate::workspace::WorkspaceConfig::default(),
                agent_messaging: None,
                languages: None,
                acp: None,
                session_prompts: None,
                git: crate::host_git::HostGit::from_file("/dev/null"),
                tasks_line_limit: crate::tasks_md::schema::LineLimit::default(),
                timeout_cap: crate::shell::ShellBudgets::of(
                    &crate::config::ShellSettings::default(),
                )
                .limits()
                .timeout_cap,
            },
        ))
        .await
        .expect("commands should register");
        let commands = TestCommands::build(builder, session_dir.join("outputs")).await;
        let registry = commands.registry();
        let (main, subagent) = (main_launch(), subagent_launch());

        assert!(registry.is_configured(&main, "task"));
        assert!(!registry.is_reserved(&main, "task"));
        assert!(registry.is_reserved(&subagent, "task"));
    }

    #[tokio::test]
    async fn web_commands_are_registered_without_hosted_tools() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session_dir = temp.path().join("sessions/session-1");
        let mut builder = CommandRegistryBuilder::new();

        let descriptions = Box::pin(register_shared_terminal_commands(
            &mut builder,
            SharedTerminalCommandConfig {
                #[cfg(target_os = "macos")]
                computer: None,
                rules_import: None,
                subagent_models: None,
                model_listing: None,
                child_approvals: crate::subagent::ChildApprovals::new(),
                session_role: crate::fusion::SessionRole::Main,
                tui_registry: None,
                non_interactive: false,
                network_restricted: false,
                services: SharedServices::new(temp.path()),
                llm: MockLlm,
                ask_flagship: None,
                ask_balanced: None,
                ask_fast: None,
                session_id: "session-1".to_string(),
                may_dir: temp.path().to_path_buf(),
                sandbox_dir: session_dir.clone(),
                cwd: PathBuf::from("."),
                db: test_db(temp.path()).await,
                ask_user: None,
                imagine: None,
                task_runtime: TaskRuntimeKind::Local,
                task_broker: None,
                tunnel_broker: None,
                browser_broker: None,
                register_skills_broker: None,
                workspace_request_broker: None,
                subagents: test_subagents(),
                subagent_tracker: SubagentTracker::default(),
                request_parameters: Parameters::default(),
                issue_store: test_issue_store(temp.path()).await,
                task_events: crate::harness::working_document::WorkEvents::new(),
                publish_gate: None,
                live_config: None,
                workspace_config: crate::workspace::WorkspaceConfig::default(),
                agent_messaging: None,
                languages: None,
                acp: None,
                session_prompts: None,
                git: crate::host_git::HostGit::from_file("/dev/null"),
                tasks_line_limit: crate::tasks_md::schema::LineLimit::default(),
                timeout_cap: crate::shell::ShellBudgets::of(
                    &crate::config::ShellSettings::default(),
                )
                .limits()
                .timeout_cap,
            },
        ))
        .await
        .expect("commands should register")
        .descriptions;

        let built = TestCommands::build(builder, session_dir.join("outputs")).await;
        let registry = built.registry();
        assert!(!registry.is_configured(&main_launch(), "websearch"));
        assert!(registry.is_configured(&main_launch(), "webfetch"));
        assert!(!descriptions.iter().any(|(name, _)| name == "websearch"));
        assert!(descriptions.iter().any(|(name, _)| name == "webfetch"));
    }

    /// Registers the shared commands for a session rooted at `session_dir`
    /// on `runtime`, as the user `git` names.
    async fn register_for(
        temp: &std::path::Path,
        session_dir: &std::path::Path,
        runtime: TaskRuntimeKind,
        git: crate::host_git::HostGit,
    ) -> Result<(CommandRegistryBuilder, SharedTerminalCommands), TerminalCommandsError> {
        let mut builder = CommandRegistryBuilder::new();
        let commands = Box::pin(register_shared_terminal_commands(
            &mut builder,
            SharedTerminalCommandConfig {
                #[cfg(target_os = "macos")]
                computer: None,
                rules_import: None,
                subagent_models: None,
                model_listing: None,
                child_approvals: crate::subagent::ChildApprovals::new(),
                session_role: crate::fusion::SessionRole::Main,
                tui_registry: None,
                non_interactive: false,
                network_restricted: false,
                services: SharedServices::new(session_dir),
                llm: MockLlm,
                ask_flagship: None,
                ask_balanced: None,
                ask_fast: None,
                session_id: "session-1".to_string(),
                may_dir: temp.to_path_buf(),
                sandbox_dir: session_dir.to_path_buf(),
                cwd: PathBuf::from("."),
                db: test_db(temp).await,
                ask_user: None,
                imagine: None,
                task_runtime: runtime,
                task_broker: None,
                tunnel_broker: None,
                browser_broker: None,
                register_skills_broker: None,
                workspace_request_broker: None,
                subagents: test_subagents(),
                subagent_tracker: SubagentTracker::default(),
                request_parameters: Parameters::default(),
                issue_store: test_issue_store(temp).await,
                task_events: crate::harness::working_document::WorkEvents::new(),
                publish_gate: None,
                live_config: None,
                workspace_config: crate::workspace::WorkspaceConfig::default(),
                agent_messaging: None,
                languages: None,
                acp: None,
                session_prompts: None,
                git,
                tasks_line_limit: crate::tasks_md::schema::LineLimit::default(),
                timeout_cap: crate::shell::ShellBudgets::of(
                    &crate::config::ShellSettings::default(),
                )
                .limits()
                .timeout_cap,
            },
        ))
        .await?;
        Ok((builder, commands))
    }

    /// git calls `sign-commit`, the model never does: it runs in the
    /// sandbox but is not in the command table the model reads.
    #[tokio::test]
    async fn the_signer_command_is_registered_but_not_described_to_the_model() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session_dir = temp.path().join("sessions/session-1");
        let user = crate::commit_signing::test_user::TestUser::new(&temp.path().join("user"));

        let (builder, commands) = Box::pin(register_for(
            temp.path(),
            &session_dir,
            TaskRuntimeKind::Local,
            user.host(),
        ))
        .await
        .expect("commands should register");

        let built = TestCommands::build(builder, session_dir.join("outputs")).await;
        assert!(
            built
                .registry()
                .is_configured(&main_launch(), crate::commit_signing::SIGN_COMMAND)
        );
        assert!(
            !commands
                .descriptions
                .iter()
                .any(|(name, _)| name == crate::commit_signing::SIGN_COMMAND)
        );
    }

    /// A container's `HOME` is its mount of the session directory, so it
    /// reads the same `.gitconfig`, which names the signer by the path the
    /// container sees.
    #[tokio::test]
    async fn a_container_session_names_the_signer_by_its_container_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session_dir = temp.path().join("sessions/session-1");
        let user = crate::commit_signing::test_user::TestUser::new(&temp.path().join("user"));

        let (builder, _) = Box::pin(register_for(
            temp.path(),
            &session_dir,
            TaskRuntimeKind::Container,
            user.host(),
        ))
        .await
        .expect("commands should register");

        assert!(
            TestCommands::build(builder, session_dir.join("outputs"))
                .await
                .registry()
                .is_configured(&main_launch(), crate::commit_signing::SIGN_COMMAND)
        );
        let program = std::process::Command::new("git")
            .args(["config", "--file"])
            .arg(session_dir.join(".gitconfig"))
            .args(["--get", "gpg.ssh.program"])
            .output()
            .expect("git runs");
        assert_eq!(
            String::from_utf8_lossy(&program.stdout).trim(),
            "/workspace/.config/may/ssh-sign"
        );
        // The script itself is on the host side of the mount.
        assert!(session_dir.join(".config/may/ssh-sign").is_file());
    }

    /// Without the sandbox's git configuration its commits would go out
    /// unsigned, so registration fails and the agent is not built.
    #[tokio::test]
    async fn a_sandbox_git_configuration_that_cannot_be_written_fails_registration() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session_dir = temp.path().join("sessions/session-1");
        std::fs::create_dir_all(&session_dir).expect("session dir");
        // `.config` is a file, so the signer has no directory to live in.
        std::fs::write(session_dir.join(".config"), "").expect("blocker");
        let user = crate::commit_signing::test_user::TestUser::new(&temp.path().join("user"));

        let Err(error) = Box::pin(register_for(
            temp.path(),
            &session_dir,
            TaskRuntimeKind::Local,
            user.host(),
        ))
        .await
        else {
            panic!("registration succeeded");
        };

        assert!(
            matches!(error, TerminalCommandsError::Signing(_)),
            "{error}"
        );
    }

    #[test]
    fn a_catalog_entry_is_the_whole_first_sentence_on_one_line() {
        assert_eq!(
            short_description(
                "`computer <action> ...` — the session's virtual desktop.\n\nActions follow."
            ),
            "`computer <action> ...` — the session's virtual desktop"
        );
        assert_eq!(
            short_description("Track work as issues: create, view,\nlist and close. More."),
            "Track work as issues: create, view, list and close"
        );
        assert_eq!(
            short_description("Runs on aither 0.16.0 builds"),
            "Runs on aither 0.16.0 builds"
        );
    }

    #[test]
    fn the_glab_refusal_renders() {
        use askama::Template;
        let text = GlabRefused.render().expect("the glab refusal renders");
        assert!(text.contains("`glab`"), "{text}");
        assert!(text.contains("`issue`"), "{text}");
    }

    /// Regression matrix exercising CLI parsing, schema validation, and typed
    /// deserialization across every registered IPC command surface.
    #[test]
    fn ipc_command_cli_regression_matrix() {
        fn parse<A: schemars::JsonSchema + serde::de::DeserializeOwned>(argv: &[&str]) -> A {
            let schema = serde_json::to_value(schemars::schema_for!(A)).expect("schema");
            crate::ipc::validate_positional_layout(&schema).expect("positional layout");
            let words: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
            let value = crate::ipc::cli_to_json(&schema, &words)
                .unwrap_or_else(|err| panic!("cli_to_json failed for {argv:?}: {err}"));
            serde_json::from_value(value).unwrap_or_else(|err| {
                panic!("deserialize failed for {argv:?}: {err}");
            })
        }

        // `session` — subcommands including multi-word search/find and inspect/messages/list
        let _: crate::agent::session_tool::SessionArgs = parse(&[
            "search",
            "decode meter UsageUpdate TokenEstimate 877",
            "--limit",
            "10",
        ]);
        let _: crate::agent::session_tool::SessionArgs = parse(&["search", "decode", "meter"]);
        let _: crate::agent::session_tool::SessionArgs = parse(&["find", "foo", "bar"]);
        let _: crate::agent::session_tool::SessionArgs = parse(&["inspect", "ray-option"]);
        let _: crate::agent::session_tool::SessionArgs =
            parse(&["messages", "ray-option", "--around", "42", "--context", "5"]);
        let _: crate::agent::session_tool::SessionArgs = parse(&["list"]);

        // `board` — bare default subcommand, flags on default, post, members
        let _: crate::swarm::BoardArgs = parse(&[]);
        let _: crate::swarm::BoardArgs = parse(&["--all", "--since", "2", "--limit", "10"]);
        let _: crate::swarm::BoardArgs = parse(&["post", "status update"]);
        let _: crate::swarm::BoardArgs = parse(&["members"]);

        // `sidekick` — positional prompt & --async
        let _: crate::fusion::SidekickArgs = parse(&["run cargo test", "--async"]);

        // `repo` — trust read/set/positional, clone
        let _: crate::agent::repo_tool::RepoArgs = parse(&["trust"]);
        let _: crate::agent::repo_tool::RepoArgs = parse(&["trust", "set", "full"]);
        let _: crate::agent::repo_tool::RepoArgs = parse(&["trust", "full"]);
        let _: crate::agent::repo_tool::RepoArgs = parse(&["trust", "--set", "local-branch"]);
        let _: crate::agent::repo_tool::RepoArgs = parse(&["clone", "--new"]);

        // `subagent` & `explore` & `send_message`
        let sub_approve: SubagentArgs = parse(&["approve", "--id", "req-1"]);
        assert!(sub_approve.call().is_ok());
        let sub_deny: SubagentArgs = parse(&["deny", "--id", "req-1", "--reason", "not needed"]);
        assert!(sub_deny.call().is_ok());
        let sub_named: SubagentArgs = parse(&["explore", "trace foo", "--tier", "fast"]);
        assert!(sub_named.call().is_ok());
        let _: ExploreArgs = parse(&["find where ipc parses flags"]);
        let _: crate::subagent::SendMessageArgs = parse(&["done with phase 1"]);

        // `pr` — open with `#12` issue number, adopt without --repo, show, list
        let pr_open: PrArgs = parse(&["open", "--title", "fix ipc", "--issue", "#12"]);
        assert!(matches!(
            pr_open,
            PrArgs::Open {
                issue: Some(12),
                ..
            }
        ));
        let _: PrArgs = parse(&["adopt", "42"]);
        let _: PrArgs = parse(&["show", "#1449"]);
        let _: PrArgs = parse(&["list", "--state", "open"]);

        // `issue` — hyphenated subcommands (`blocked-by`, `sub-issue`), repeatable flags
        let _: crate::agent::issue_tool::IssueArgs = parse(&[
            "create",
            "bug",
            "session search fails",
            "--labels",
            "ipc",
            "--labels",
            "8080",
        ]);
        let _: crate::agent::issue_tool::IssueArgs =
            parse(&["blocked-by", "10", "--add", "1", "--add", "2"]);
        let _: crate::agent::issue_tool::IssueArgs = parse(&["sub-issue", "10", "--add", "11"]);
        let _: crate::agent::issue_tool::IssueArgs = parse(&["search", "decode meter"]);

        // `ci`
        let _: crate::agent::ci_tool::CiArgs = parse(&["stats"]);
        let _: crate::agent::ci_tool::CiArgs = parse(&["slow", "#1449"]);
        let _: crate::agent::ci_tool::CiArgs = parse(&["queue"]);

        // `ask_user` & `withdraw_ask_user` — numeric/bool/null/bracket options stay strings
        let asked: crate::agent::ask_user_tool::AskUserArgs = parse(&[
            "Which port?",
            "--option",
            "8080",
            "--option",
            "true",
            "--option",
            "null",
            "--option",
            "[]",
        ]);
        assert_eq!(asked.option, vec!["8080", "true", "null", "[]"]);
        let _: crate::agent::ask_user_tool::WithdrawAskUserArgs = parse(&["req-1"]);

        // `task` — space-separated boolean `--needs-network false`
        let task: crate::agent::task_tool::TaskArgs = parse(&[
            "nightly",
            r#"{"kind":"time","triggerType":"cron","cronUtc":"0 2 * * *"}"#,
            "300",
            "--script-inline",
            "cargo test",
            "--needs-network",
            "false",
        ]);
        assert_eq!(task.needs_network, Some(false));

        // `btw`, `agent`, `pipe`, `tui`, `serve`, `tunnel`, `browser`, `search`, `debug`, `models`, `ask`, `imagine`, `request_workspace`, `register-skills`, `global-rules`
        let _: crate::agent_link::BtwArgs = parse(&["worker", "what branch are you on?"]);
        let _: crate::agent_link::AgentArgs = parse(&["list"]);
        let _: crate::agent_link::AgentArgs = parse(&["send", "worker", "ready"]);
        let _: crate::agent::pipe_tool::PipeArgs = parse(&["1234", "0", "--stdout"]);
        let _: crate::agent::tui_tool::TuiArgs = parse(&["open", "--cols", "100", "htop"]);
        let _: crate::agent::serve_tool::ServeArgs =
            parse(&["--port", "3000", "--", "npm", "run", "dev"]);
        let _: crate::agent::tunnel_tool::TunnelArgs = parse(&["http://localhost:8787"]);
        let _: crate::agent::browser_tool::BrowserArgs = parse(&["open"]);
        let _: crate::agent::browser_tool::BrowserArgs = parse(&["cdp-endpoint"]);
        let _: crate::agent::browser_tool::BrowserArgs = parse(&["read", "https://example.com"]);
        let _: crate::code_search::CodeSearchArgs = parse(&["cli_to_json"]);
        let _: aither_dap::DebugArgs =
            parse(&["step-in", "--thread-id", "1", "--timeout-ms", "500"]);
        let _: crate::agent::models_tool::ModelsArgs = parse(&[]);
        let _: crate::ipc::ask::AskArgs = parse(&["summarize this"]);
        let _: crate::agent::imagine::ImagineArgs = parse(&["a geometric icon", "1024x1024"]);
        let _: crate::workspace_request::RequestWorkspaceArgs = parse(&["/tmp/work"]);
        let _: crate::agent::register_tool::RegisterPathArgs = parse(&["skills/custom"]);
        let _: crate::rules_import::GlobalRulesArgs = parse(&["keep"]);
        let _: crate::rules_import::GlobalRulesArgs = parse(&["write", "# rules"]);
        #[cfg(target_os = "macos")]
        let _: crate::agent::computer_tool::ComputerArgs = parse(&["screenshot"]);

        // Subcommand `--help` renders the subcommand's own flags instead of top-level list
        let debug_schema =
            serde_json::to_value(schemars::schema_for!(aither_dap::DebugArgs)).expect("schema");
        let debug_help = crate::ipc::schema_to_help_for(
            &debug_schema,
            &["step-in".to_string(), "--help".to_string()],
        );
        assert!(debug_help.contains("--thread-id"), "{debug_help}");
        assert!(!debug_help.contains("Subcommands:"), "{debug_help}");
    }
}
