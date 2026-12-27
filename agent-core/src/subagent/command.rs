//! The `subagent` command: runs a child agent on a brief and returns only its
//! final result.
//!
//! A call resolves what to run (a definition, the caller's own context as a
//! `fork`, a connected external agent, or a finished subagent to `resume`),
//! gives it a shell of its own derived from the caller's, registers the run
//! with the caller's [`SubagentRuns`], runs it and reports the result, the
//! commits it made and the id that continues it.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use aither_agent::context::{CacheLifetime, ContextPolicy, HandoffDocument};
use aither_agent::{
    Agent, AgentBuilder, ChildAgent, ChildEvents, ForkSnapshot, ForkSource, RunOutcome,
    SubagentRuns,
};
use aither_core::LanguageModel;
use aither_core::llm::model::ReasoningEffort;
use aither_core::llm::tool::{CancelSignal, ToolContext};
use aither_core::llm::{AgentIdentity, Approval, CallIdentity, Tool, ToolResult};
use aither_sandbox::{CommitLedger, CommitMark, SubagentGrant};

use super::approvals::ChildApproval;
use super::args::{Call, Requested, SubagentArgs};
use super::child::{ChildHooks, ChildParts, ChildSession, KeepAlive};
use super::external::{ExternalAgents, ExternalStart};
use super::finished::{CallId, Expires, Finished};
use super::report::{
    CommitListing, ForkRefusal, ForkRefused, ReadOnlySubagentBrief, SubagentBrief, SubagentError,
    SubagentReport, SubagentResult, SubagentUsage, render,
};
use super::tier::{Tier, TierModels};
use crate::agent::ModelSlot;
use crate::agent::acp_subagent::AcpSession;
use crate::agent::agents_md;
use crate::agent::runtime_context::{AgentsMdBlocks, agents_md_source, build_agents_md_blocks};
use crate::agent::subagent_tracker::{RunCard, RunUsage, SubagentTracker};
use crate::harness::compact_tool::CompactSignal;
use crate::harness::language::{LanguageGuard, WorkingText};
use crate::harness::subagent_file::{SubagentAccess, SubagentDefinition, SubagentLookup};
use crate::harness::working_document::{DocumentSpec, WorkEvent, WorkEvents, WorkingDocument};
use crate::ipc::{CommandUsage, SessionShell};
use crate::shell::{READ_TOOL, ShellToolkit};

/// What `fork` is for, as the delegating model reads it.
pub const FORK_DESCRIPTION: &str = "Continues your own context on your model; use it for work that depends on what you have read and decided";

/// The name a fork's run is reported under.
const FORK: &str = "fork";

/// The builder a [`SubagentModelResolver`] wraps.
type ResolveModel<LLM> = dyn Fn(
        &crate::ModelSelector,
        Option<ReasoningEffort>,
    ) -> futures::future::BoxFuture<'static, anyhow::Result<crate::agent::ModelSlot<LLM>>>
    + Send
    + Sync;

/// Resolves a `provider::model` selector (with an optional reasoning effort)
/// into a model slot, for a call's `--model` or a definition's `model` pin.
#[derive(Clone)]
pub struct SubagentModelResolver<LLM> {
    /// The builder.
    build: std::sync::Arc<ResolveModel<LLM>>,
}

impl<LLM> std::fmt::Debug for SubagentModelResolver<LLM> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SubagentModelResolver")
    }
}

impl<LLM> SubagentModelResolver<LLM> {
    /// Wraps `build`.
    pub fn new<F>(build: F) -> Self
    where
        F: Fn(
                &crate::ModelSelector,
                Option<ReasoningEffort>,
            )
                -> futures::future::BoxFuture<'static, anyhow::Result<crate::agent::ModelSlot<LLM>>>
            + Send
            + Sync
            + 'static,
    {
        Self {
            build: std::sync::Arc::new(build),
        }
    }

    /// The slot `selector` builds on with optional `effort`.
    ///
    /// # Errors
    /// Returns what `build` rejected.
    pub async fn resolve(
        &self,
        selector: &crate::ModelSelector,
        effort: Option<ReasoningEffort>,
    ) -> anyhow::Result<crate::agent::ModelSlot<LLM>> {
        (self.build)(selector, effort).await
    }
}

/// What every `subagent` call of a session shares.
pub struct SubagentSettings<LLM> {
    /// Usage of the runs in flight, and the cards they report; its runs are
    /// the main agent's [`SubagentRuns`].
    pub tracker: SubagentTracker,
    /// The requests runs put to the agent that launched them: a call watches
    /// its children's and `subagent approve`/`deny` answers them.
    pub approvals: super::ChildApprovals,
    /// The model of each tier.
    pub tiers: TierModels<LLM>,
    /// Builds a model for an explicit `provider::model`; `None` refuses
    /// `--model` calls and `model = "..."` definitions.
    pub models: Option<SubagentModelResolver<LLM>>,
    /// The definitions May supplies, by name.
    pub definitions: BTreeMap<String, SubagentDefinition>,
    /// The session's own directory: where `agents/` is looked in when the
    /// call names no other.
    pub base_dir: PathBuf,
    /// The requests the main agent publishes, which a fork starts from.
    pub fork_source: ForkSource,
    /// The tools every agent of the session registers.
    pub toolkit: ShellToolkit,
    /// What a read-only subagent's shell escalates through: nothing its
    /// scripts run may leave the sandbox.
    pub read_only_permissions: crate::terminal_permission_handler::TerminalPermissionHandler,
    /// Holds prompts to the working language.
    pub languages: Option<LanguageGuard>,
    /// The connected external agents.
    pub externals: ExternalAgents,
    /// Where the starts and ends of runs are recorded for the main agent's
    /// working document.
    pub work: WorkEvents,
    /// The working document each subagent keeps in its own space.
    pub document: Option<DocumentSpec>,
    /// The reminder that keeps a subagent going while its document has
    /// open rows.
    pub continue_reminder: Option<String>,
    /// The instruction blocks every subagent's context starts with.
    pub instructions: Vec<String>,
    /// The cache lifetime a subagent's context runs with.
    pub cache_lifetime: CacheLifetime,
    /// Cache keep-alives, for a provider whose cache is short enough to go
    /// cold while a subagent waits.
    pub keep_alive: Option<KeepAlive>,
    /// Shared per-call image store so subagent tool hooks attach & OCR command images.
    pub call_images: Option<crate::ipc::CallImageStore>,
    /// Shared native OCR runtime so subagents reuse the session's initialized backend.
    pub vision_ocr: crate::vision_ocr::VisionOcr,
    /// The session's secrets: tool results a subagent sees and the output it
    /// returns are redacted with it, fail closed.
    pub redactor: crate::secrets::SecretRedactor,
    /// The host git a run's diff is taken with.
    pub git: crate::host_git::HostGit,
    /// Where the global `AGENTS.md` is read for a named subagent.
    pub global_agents: Option<PathBuf>,
    /// Session ID owning subagent runs (used for scoped debug teardown).
    pub session_id: String,
    /// Host debug broker torn down per writable subagent when its run ends.
    pub debug_broker: crate::debug::DebugBroker,
    /// Finalized session command registry used to derive per-subagent IPC bridges.
    ///
    /// Refuses `tui` on read-only subagents and scopes writable subagent `tui`
    /// sessions to the subagent's own shell.
    pub registry: crate::ipc::RegistrySlot,
    /// Live shell timeout cap applied to subagent `tui open` calls.
    pub timeout_cap: aither_sandbox::LiveDuration,
    /// Shared hashline `edit`-bypass notice store attached to writable
    /// subagents when `[experimental] hashline` is enabled.
    pub edit_bypass_notices: Option<crate::command_policy::EditBypassNotices>,
    /// Optional `repo-search` handle used to probe whether the target repository
    /// already has a ready index when launching `explore`.
    pub repo_search: Option<crate::repo_search::RepoSearch>,
    /// Command name exposing indexed code search (`search`, or `rag` in hashline mode).
    pub indexed_search_command: &'static str,
    /// Host working directory of the session; fallback when `explore` is launched
    /// from the session sandbox directory rather than inside a git worktree.
    pub session_cwd: Option<PathBuf>,
}

impl<LLM> std::fmt::Debug for SubagentSettings<LLM> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentSettings").finish_non_exhaustive()
    }
}

/// The subagents a session can continue, and what its calls share.
pub struct SubagentService<LLM: LanguageModel + 'static> {
    settings: SubagentSettings<LLM>,
    finished: Finished<Held<LLM>>,
}

impl<LLM: LanguageModel + 'static> std::fmt::Debug for SubagentService<LLM> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentService").finish_non_exhaustive()
    }
}

impl<LLM: LanguageModel + 'static> std::fmt::Debug for SubagentCommand<LLM> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentCommand").finish_non_exhaustive()
    }
}

impl<LLM: LanguageModel + 'static> SubagentService<LLM> {
    /// The service of a session.
    #[must_use]
    pub fn new(settings: SubagentSettings<LLM>) -> Arc<Self> {
        Arc::new(Self {
            settings,
            finished: Finished::default(),
        })
    }

    /// The runs in flight.
    #[must_use]
    pub const fn runs(&self) -> &SubagentRuns {
        self.settings.tracker.runs()
    }
}

/// How a subagent runs.
enum Body<LLM: LanguageModel + 'static> {
    /// An in-process agent.
    Agent(Box<ChildSession<LLM>>),
    /// A connected agent behind a protocol, and the shell whose space and
    /// grants its processes run with.
    External {
        session: Box<AcpSession>,
        shell: Option<Arc<SessionShell>>,
        tui_registry: Option<crate::agent::tui_tool::TuiRegistry>,
    },
}

impl<LLM: LanguageModel + 'static> ChildAgent for Body<LLM> {
    async fn run(
        &mut self,
        prompt: &str,
        events: &ChildEvents,
        cancel: CancelSignal,
    ) -> RunOutcome {
        match self {
            Self::Agent(session) => session.run(prompt, events, cancel).await,
            Self::External { session, .. } => session.run(prompt, events, cancel).await,
        }
    }
}

/// A subagent the caller can continue.
struct Held<LLM: LanguageModel + 'static> {
    name: String,
    tier: Option<Tier>,
    model: Option<String>,
    ledger: Option<CommitLedger>,
    /// The directories its grant hands over, a run's diff covers them.
    granted: Vec<PathBuf>,
    working_copies: Vec<PathBuf>,
    /// The read-only workspace directory named on a confined subagent's first prompt.
    readonly_workspace: Option<PathBuf>,
    body: Body<LLM>,
}

impl<LLM: LanguageModel + 'static> Held<LLM> {
    /// The directories a run's diff is taken of: the granted directories, then
    /// the working copies the space was prepared with.
    fn diff_roots(&self) -> Vec<PathBuf> {
        self.granted
            .iter()
            .chain(&self.working_copies)
            .cloned()
            .collect()
    }

    /// Whether this subagent is read-only (confined to inspecting the caller's
    /// workspace).
    const fn is_read_only(&self) -> bool {
        self.readonly_workspace.is_some()
    }

    /// The subagent's own isolated space directory (`shell.working_dir()`).
    fn space_dir(&self) -> Option<&Path> {
        match &self.body {
            Body::Agent(session) => Some(session.shell().working_dir().as_path()),
            Body::External { shell, .. } => {
                shell.as_ref().map(|shell| shell.working_dir().as_path())
            }
        }
    }
}

impl<LLM: LanguageModel + 'static> Expires for Held<LLM> {
    fn expired(&self) -> Option<CacheLifetime> {
        match &self.body {
            Body::Agent(session) => session.expired(),
            Body::External { .. } => None,
        }
    }
}

/// What a fresh agent is built from, once its run is registered.
struct Pending<LLM: LanguageModel + 'static> {
    name: String,
    /// The tier the run reports; `None` for an explicitly chosen model.
    tier: Option<Tier>,
    /// The model the agent is built on.
    slot: ModelSlot<LLM>,
    /// The model name the run reports.
    model: String,
    shell: Arc<SessionShell>,
    tui_registry: Option<crate::agent::tui_tool::TuiRegistry>,
    source: Source,
    /// The directories the grant hands over, a run's diff covers them.
    granted: Vec<PathBuf>,
    /// The `AGENTS.md` blocks a named call's context gets; empty for a fork,
    /// which inherits the parent's.
    agents: AgentsMdBlocks,
    /// Set for `explore` only when the target repository already has a ready index.
    indexed_search_command: Option<&'static str>,
    /// The caller's workspace directory for read-only subagents that skip cloning.
    readonly_workspace: Option<PathBuf>,
}

enum Source {
    Definition(Box<SubagentDefinition>),
    Fork(Arc<ForkSnapshot>),
}

/// What a call runs.
enum Ready<LLM: LanguageModel + 'static> {
    Continue(Box<Held<LLM>>),
    Fresh(Box<Pending<LLM>>),
    External(Box<Held<LLM>>),
}

/// What the wait on a spawned run resolves to.
enum Awaited<LLM: LanguageModel + 'static> {
    /// The run ended.
    Done(RunOutcome, Held<LLM>),
    /// One of its children put a request to this call's agent.
    Approval(ChildApproval),
    /// The run task died without reporting.
    Lost,
}

/// Releases the id a continuation checked out when the call is dropped
/// before it stored the subagent back.
struct Checkout<'a, LLM: LanguageModel + 'static> {
    finished: &'a Finished<Held<LLM>>,
    id: Option<String>,
}

impl<LLM: LanguageModel + 'static> Drop for Checkout<'_, LLM> {
    fn drop(&mut self) {
        if let Some(id) = &self.id {
            self.finished.release_checked_out(id);
        }
    }
}

/// The `subagent` command, bound to the shell of the agent calling it.
pub struct SubagentCommand<LLM: LanguageModel + 'static> {
    service: Arc<SubagentService<LLM>>,
    shell: Option<SessionShell>,
    launch: Option<aither_sandbox::LaunchId>,
    cards: bool,
}

impl<LLM: LanguageModel + 'static> SubagentCommand<LLM> {
    /// The command of `service` for the agent whose shell is `shell`;
    /// without one, nothing that needs a shell can run.
    #[must_use]
    pub const fn new(service: Arc<SubagentService<LLM>>, shell: Option<SessionShell>) -> Self {
        Self {
            service,
            shell,
            launch: None,
            cards: false,
        }
    }

    /// Binds the owning terminal launch so foreground runs hold the shell's
    /// foreground window while executing instead of auto-promoting to a
    /// background job.
    #[must_use]
    pub const fn with_launch(mut self, launch: Option<aither_sandbox::LaunchId>) -> Self {
        self.launch = launch;
        self
    }

    /// Reports every run as the card of the terminal call that started it.
    #[must_use]
    pub const fn with_cards(mut self) -> Self {
        self.cards = true;
        self
    }
}

impl<LLM: LanguageModel + Clone + Sync + 'static> SubagentCommand<LLM> {
    fn settings(&self) -> &SubagentSettings<LLM> {
        &self.service.settings
    }

    fn caller_dir<'a>(&'a self, caller: Option<&'a Path>) -> &'a Path {
        caller
            .or_else(|| {
                self.shell
                    .as_ref()
                    .map(|shell| shell.working_dir().as_path())
            })
            .unwrap_or_else(|| &self.settings().base_dir)
    }

    fn lookup<'a>(&'a self, caller: Option<&'a Path>) -> SubagentLookup<'a> {
        SubagentLookup {
            definitions: &self.settings().definitions,
            working_dir: self.caller_dir(caller),
        }
    }

    fn check_prompt_language(&self, prompt: &str) -> anyhow::Result<()> {
        if let Some(guard) = &self.settings().languages {
            guard
                .check_working(prompt, WorkingText::Internal)
                .map_err(|refusal| crate::agent::notices::subagent_language_refused(&refusal))?;
        }
        Ok(())
    }

    /// Validates the brief (from inline text or `-` stdin), rejecting empty
    /// briefs and checking the working language.
    fn resolve_prompt(&self, args: &SubagentArgs) -> anyhow::Result<String> {
        let Some(raw) = args.prompt.as_deref() else {
            anyhow::bail!(
                "missing brief: pass \"<brief>\" inline or `-` to read from stdin (e.g. `subagent {} - < file` or `subagent {} - <<'EOF'`)",
                args.name,
                args.name
            );
        };
        let prompt = raw.trim();
        if prompt.is_empty() {
            anyhow::bail!("subagent prompt is empty");
        }
        self.check_prompt_language(prompt)?;
        Ok(prompt.to_string())
    }

    fn refuse_fork(refusal: &ForkRefusal) -> anyhow::Error {
        anyhow::anyhow!(render(&ForkRefused { reason: refusal }))
    }

    /// Answers a request a subagent parked for `decided_by` — the agent its
    /// launching call names, never another.
    fn answer(
        &self,
        decided_by: &CallIdentity,
        id: &str,
        approval: Approval,
    ) -> anyhow::Result<ToolResult> {
        let approved = approval.is_approved();
        let undecided = self
            .service
            .settings
            .approvals
            .decide(id, decided_by.agent(), approval);
        anyhow::ensure!(
            undecided.is_none(),
            "no request `{id}` of a subagent you launched awaits your decision"
        );
        Ok(ToolResult::text(render(&super::report::ApprovalAnswered {
            id,
            approved,
        })))
    }

    /// The main agent's request a fork starts from.
    fn fork_snapshot(&self) -> anyhow::Result<Arc<ForkSnapshot>> {
        if self.shell.is_none() {
            return Err(Self::refuse_fork(&ForkRefusal::NoShell));
        }
        let snapshot = self
            .settings()
            .fork_source
            .latest()
            .ok_or_else(|| Self::refuse_fork(&ForkRefusal::NothingSent))?;
        if !snapshot.allows_fork() {
            return Err(Self::refuse_fork(&ForkRefusal::NearCompaction {
                usage: snapshot.usage() * 100.0,
                compaction: snapshot.compaction_usage() * 100.0,
            }));
        }
        Ok(snapshot)
    }

    /// Launches a subagent shell derived from the caller's.
    ///
    /// A `confined` subagent stays inside the sandbox and cannot open `tui`
    /// sessions; a writable subagent gets an isolated `TuiRegistry` torn down
    /// when its run finishes.
    async fn launch(
        &self,
        grant: SubagentGrant,
        caller: Option<&Path>,
        name: &str,
        confined: bool,
    ) -> anyhow::Result<(
        Arc<SessionShell>,
        Option<crate::agent::tui_tool::TuiRegistry>,
    )> {
        let Some(shell) = &self.shell else {
            anyhow::bail!("a subagent needs the shell of the agent that launches it");
        };
        let mut shell = shell
            .subagent(grant, caller, name)
            .await
            .map_err(|error| anyhow::anyhow!("failed to create the subagent's shell: {error}"))?;
        if confined {
            shell = shell.with_approver(self.settings().read_only_permissions.clone());
        }
        if let Some(base_registry) = self.settings().registry.get() {
            let sub_slot = crate::ipc::ShellSlot::new();
            if confined {
                let sub_registry = base_registry.refuse_command(
                    "tui",
                    "Unavailable in read-only subagents",
                    crate::agent::tui_tool::read_only_tui_refusal(),
                );
                shell = shell.with_ipc(crate::ipc::CommandBridge::new(
                    sub_registry,
                    sub_slot.clone(),
                ));
                let shell = Arc::new(shell);
                sub_slot.bind(&shell);
                return Ok((shell, None));
            }
            let sub_tui = crate::agent::tui_tool::TuiRegistry::new();
            let tui_for_bridge = sub_tui.clone();
            let timeout_cap = self.settings().timeout_cap.clone();
            let sub_registry = base_registry.replace_bound_image_tool("tui", move |binding| {
                crate::agent::tui_tool::TuiTool::new(
                    binding.shell.cloned(),
                    binding.launch.clone(),
                    tui_for_bridge.clone(),
                    timeout_cap.clone(),
                )
            });
            shell = shell.with_ipc(crate::ipc::CommandBridge::new(
                sub_registry,
                sub_slot.clone(),
            ));
            let shell = Arc::new(shell);
            sub_slot.bind(&shell);
            return Ok((shell, Some(sub_tui)));
        }
        Ok((Arc::new(shell), None))
    }

    async fn start_external(
        &self,
        agent: &str,
        requested: Requested<'_>,
        caller: Option<&Path>,
    ) -> anyhow::Result<Held<LLM>> {
        let external = self.settings().externals.get(agent)?;
        let working_dir = self.caller_dir(caller);
        // The agent and its commands run in the space and with the grants of
        // this shell, as a native subagent's commands do.
        let (shell, tui_registry) = self
            .launch(
                requested.grant(Some(working_dir)),
                Some(working_dir),
                agent,
                false,
            )
            .await?;
        let ledger = shell.commit_ledger();
        let working_copies = shell
            .prepared_space()
            .map_or_default(|space| space.working_copies().to_vec());
        let session = external
            .backend
            .open(ExternalStart {
                sandbox: shell.sandbox(),
                working_copies: &working_copies,
            })
            .await
            .map_err(|error| anyhow::anyhow!("failed to open a '{agent}' session: {error}"))?;
        tracing::info!(subagent = %agent, "Starting external subagent");
        Ok(Held {
            name: agent.to_string(),
            tier: None,
            model: session.model(),
            ledger,
            granted: requested.granted(Some(working_dir)),
            working_copies,
            readonly_workspace: None,
            body: Body::External {
                session: Box::new(session),
                shell: Some(shell),
                tui_registry,
            },
        })
    }

    /// The slot an explicit `provider::model` builds on (with optional
    /// reasoning effort), and the name the run reports.
    async fn explicit_slot(
        &self,
        selector: &crate::ModelSelector,
        effort: Option<ReasoningEffort>,
    ) -> anyhow::Result<(ModelSlot<LLM>, String)> {
        let Some(resolve) = &self.settings().models else {
            anyhow::bail!(
                "this session builds no explicit models; run `models` to see the models a call may run on"
            );
        };
        let slot = resolve.resolve(selector, effort).await?;
        let model = slot
            .llm
            .profile()
            .await
            .map_or_else(|_| selector.to_string(), |profile| profile.name);
        Ok((slot, model))
    }

    /// Resolves everything a fresh in-process subagent needs that can fail,
    /// so its run is registered only once nothing can.
    async fn prepare(
        &self,
        call: Call<'_>,
        prompt: &str,
        caller: Option<&Path>,
    ) -> anyhow::Result<Pending<LLM>> {
        let (source, grant, name, request) = match call {
            Call::Fork { grant } => {
                let snapshot = self.fork_snapshot()?;
                (Source::Fork(snapshot), grant, FORK.to_string(), None)
            }
            Call::Named {
                name,
                grant,
                model,
                tier,
                effort,
            } => {
                let definition = self.lookup(caller).resolve(name).await?;
                if definition.access == SubagentAccess::ReadOnly && !grant.is_empty() {
                    anyhow::bail!(
                        "subagent '{name}' is read-only: it writes only its own working directory and takes no `--write` or `--commit-worktrees`"
                    );
                }
                // A `model` pin is absolute: an agent defined as an opus 5.5
                // agent is that agent only on that model. A `tier` pin fixes
                // the class, not the concrete model — it exists to abstract
                // the choice, and a call naming a concrete model brings
                // information the class cannot hold, so `--model` still wins.
                if let Some(pinned) = &definition.model
                    && (model.is_some() || tier.is_some() || effort.is_some())
                {
                    anyhow::bail!(
                        "subagent '{name}' pins its model to '{pinned}': a call chooses no model or effort"
                    );
                }
                if let Some(pinned) = definition.tier
                    && tier.is_some()
                {
                    anyhow::bail!(
                        "subagent '{name}' already pins the {} tier; omit `--tier` (or pass a concrete `--model` from `models`)",
                        pinned.short_name()
                    );
                }
                if let Some(pinned) = definition.effort
                    && effort.is_some()
                {
                    anyhow::bail!(
                        "subagent '{name}' pins its effort to '{}': omit `--effort`",
                        may_protocol::model_selector::reasoning_effort_label(pinned)
                    );
                }
                let declared = definition.tier.map(Tier::try_from).transpose()?;
                (
                    Source::Definition(Box::new(definition.clone())),
                    grant,
                    definition.name,
                    Some((declared, model, tier, effort)),
                )
            }
            Call::External { .. } | Call::Resume { .. } => {
                unreachable!("external and resumed calls do not prepare an agent")
            }
            Call::Approve { .. } | Call::Deny { .. } => {
                unreachable!("approve and deny calls are answered, never prepared")
            }
        };
        let tiers = &self.settings().tiers;
        let (tier, slot, model) = match &source {
            // A fork runs on the main agent's own model and effort.
            Source::Fork(snapshot) => {
                let profile = tiers.session.llm.profile().await.map_err(|error| {
                    anyhow::anyhow!("failed to fetch the session model profile: {error}")
                })?;
                if profile.name != snapshot.model() {
                    return Err(Self::refuse_fork(&ForkRefusal::OtherModel {
                        main: snapshot.model().to_string(),
                        fork: profile.name,
                    }));
                }
                (Some(Tier::Advanced), tiers.session.clone(), profile.name)
            }
            Source::Definition(definition) => {
                let (declared, call_model, call_tier, call_effort) =
                    request.expect("a named call carries its choice");
                if let Some(selector) = definition.model.as_ref().or(call_model.as_ref()) {
                    let effective_effort = definition.effort.or(call_effort);
                    let (slot, model) = self.explicit_slot(selector, effective_effort).await?;
                    (None, slot, model)
                } else {
                    let (tier, model) = tiers.select(prompt, call_tier.or(declared)).await?;
                    let mut slot = tiers.slot(tier).clone();
                    if let Some(pinned_effort) = definition.effort {
                        slot.parameters.reasoning_effort =
                            if may_config::effort::model_supports_reasoning_effort(&model)
                                == Some(false)
                            {
                                None
                            } else {
                                Some(pinned_effort)
                            };
                    }
                    (Some(tier), slot, model)
                }
            }
        };
        let confined = matches!(
            &source,
            Source::Definition(definition)
                if definition.access == SubagentAccess::ReadOnly
        );
        let working_dir = self.caller_dir(caller);
        let granted = grant.granted(Some(working_dir));
        let shell_grant = if confined {
            SubagentGrant::read_only()
        } else {
            grant.grant(Some(working_dir))
        };
        let (shell, tui_registry) = self.launch(shell_grant, caller, &name, confined).await?;
        let readonly_workspace = confined.then(|| {
            if working_dir == self.settings().base_dir
                && let Some(cwd) = &self.settings().session_cwd
            {
                cwd.clone()
            } else {
                working_dir.to_path_buf()
            }
        });
        // A named subagent works under the rules of where it works: its
        // granted worktree or cloned working copy, else the directory the
        // call ran in. A fork inherits the parent's blocks instead.
        let (agents, indexed_search_command) = match &source {
            Source::Definition(definition) => {
                let root = granted
                    .first()
                    .cloned()
                    .or_else(|| {
                        shell
                            .prepared_space()
                            .and_then(|space| space.working_copies().first().cloned())
                    })
                    .or_else(|| readonly_workspace.clone())
                    .unwrap_or_else(|| working_dir.to_path_buf());
                let agents_fut = load_agents_md(self.settings().global_agents.as_deref(), &root);
                // Probe the caller's checkout (matching `CodeSearchTool`'s default worktree),
                // never an ephemeral child clone which has no index of its own.
                let indexed_fut = async {
                    if definition.name != "explore" {
                        return None;
                    }
                    let repo_search = self.settings().repo_search.as_ref()?;
                    let caller_dir = working_dir.to_path_buf();
                    let fallback = self.settings().session_cwd.clone();
                    let worktree = blocking::unblock(move || {
                        crate::repo_search::worktree_root(&caller_dir).or_else(|| {
                            fallback
                                .as_deref()
                                .and_then(crate::repo_search::worktree_root)
                        })
                    })
                    .await?;
                    repo_search
                        .worktree_index_ready(&worktree)
                        .await
                        .then_some(self.settings().indexed_search_command)
                };
                futures_lite::future::zip(agents_fut, indexed_fut).await
            }
            Source::Fork(_) => (AgentsMdBlocks::default(), None),
        };
        Ok(Pending {
            name,
            tier,
            slot,
            model,
            shell,
            tui_registry,
            source,
            granted,
            agents,
            indexed_search_command,
            readonly_workspace,
        })
    }

    /// Builds the agent of `pending` under the identity its run was
    /// registered with.
    fn build(&self, pending: Pending<LLM>, identity: AgentIdentity, usage: RunUsage) -> Held<LLM> {
        let settings = self.settings();
        let Pending {
            name,
            tier,
            slot,
            model,
            shell,
            tui_registry,
            source,
            granted,
            agents,
            indexed_search_command,
            readonly_workspace,
        } = pending;
        let floor = match &source {
            Source::Definition(_) => ContextPolicy::default().compaction_floor,
            Source::Fork(snapshot) => snapshot.policy().compaction_floor,
        };
        // The valve starts at the same floor the policy reports, so the first
        // sync does not see a zero floor where the context never was empty.
        let valve = Arc::new(CompactSignal::with_floor(floor));
        let requested = Arc::new(AtomicBool::new(false));
        let child_hooks = ChildHooks::compacting(Some(valve.clone()), requested.clone())
            .with_redactor(settings.redactor.clone());
        let child_hooks = match settings.call_images.clone() {
            Some(call_images) => child_hooks.with_image_ocr(
                settings.vision_ocr.clone(),
                call_images,
                shell.output_store().dir().to_path_buf(),
            ),
            None => child_hooks,
        };
        let agent_path = aither_agent::AgentPath::of(&identity);
        let writable = !matches!(
            &source,
            Source::Definition(definition) if definition.access == SubagentAccess::ReadOnly
        );
        let mut builder = AgentBuilder::new(slot.llm.clone())
            .hooks(child_hooks)
            .identity(identity);
        match &source {
            Source::Definition(definition) => {
                let mut parameters = slot.parameters;
                if settings.toolkit.is_truman_mode() {
                    crate::truman::disable_hosted_web_tools(&mut parameters);
                }
                builder = builder
                    .request_parameters(parameters)
                    .claude_cache_ttl(crate::cache_lifetime::claude_cache_ttl(
                        settings.cache_lifetime,
                    ))
                    .cache_lifetime(settings.cache_lifetime)
                    .instruction(definition.prompt.clone());
                if let Some(search_cmd) = indexed_search_command {
                    builder =
                        builder.instruction(render(&super::report::ExploreIndexed { search_cmd }));
                }
                for block in &settings.instructions {
                    builder = builder.instruction(block.clone());
                }
                if let Some(rules) = agents.rules() {
                    builder = builder.instruction(rules.to_string());
                }
                if let Some(global) = agents.global() {
                    builder = builder.external_content("global_agents_md", global.clone());
                }
                if let Some(root) = agents.root() {
                    builder = builder.external_content("agents_md", root.clone());
                }
            }
            Source::Fork(snapshot) => {
                builder = builder.forked_from(snapshot);
            }
        }
        builder = settings
            .toolkit
            .register(builder, &shell, Some(valve.clone()));
        if writable && let Some(notices) = &settings.edit_bypass_notices {
            builder = builder.context_source(
                crate::agent::edit_bypass_alerts::EditBypassAlerts::for_agent(
                    notices.clone(),
                    agent_path,
                ),
            );
        }
        if let Some(spec) = &settings.document {
            // Its own inbox: the main agent's holds the starts and ends of
            // the main agent's runs, which are not this one's to answer.
            let mut document = WorkingDocument::new(spec, shell.working_dir(), WorkEvents::new());
            if let Some(reminder) = &settings.continue_reminder {
                document = document.with_continue_reminder(reminder.clone());
            }
            builder = builder.context_source(document);
        }
        let agent: Agent<LLM, ChildHooks, LLM, HandoffDocument> = builder.build();
        let ledger = shell.commit_ledger();
        let working_copies = shell
            .prepared_space()
            .map_or_default(|space| space.working_copies().to_vec());
        tracing::info!(subagent = %name, model = %model, "Starting subagent");
        let session = ChildSession::new(
            agent,
            requested,
            shell,
            tui_registry,
            ChildParts {
                name: name.clone(),
                valve: Some(valve),
                floor,
                keep_alive: settings.keep_alive,
                read_tool: READ_TOOL,
                usage: Some(usage),
                read_epochs: settings.toolkit.read_epochs().clone(),
            },
        );
        Held {
            name,
            tier,
            model: Some(model),
            ledger,
            granted,
            working_copies,
            readonly_workspace,
            body: Body::Agent(Box::new(session)),
        }
    }

    /// What a call runs: the finished subagent `resume` names, or what a
    /// fresh one is built from. The id is leased before anything starts, so
    /// no work is lost to a missing id.
    async fn acquire(
        &self,
        call: Call<'_>,
        prompt: &str,
        caller: Option<&Path>,
    ) -> anyhow::Result<(Ready<LLM>, CallId)> {
        let finished = &self.service.finished;
        match call {
            Call::Resume { id } => {
                let (id, held) = finished.checkout(id)?;
                tracing::info!(subagent = %held.name, id = %id.lease, "Continuing subagent");
                Ok((Ready::Continue(held), id))
            }
            Call::External { agent, grant } => {
                self.settings().externals.get(agent)?;
                let id = self.lease()?;
                let held = self.start_external(agent, grant, caller).await?;
                Ok((Ready::External(Box::new(held)), id))
            }
            call @ (Call::Fork { .. } | Call::Named { .. }) => {
                let id = self.lease()?;
                let pending = self.prepare(call, prompt, caller).await?;
                Ok((Ready::Fresh(Box::new(pending)), id))
            }
            Call::Approve { .. } | Call::Deny { .. } => {
                unreachable!("approve and deny calls are answered, never run")
            }
        }
    }

    fn lease(&self) -> anyhow::Result<CallId> {
        let Some(shell) = &self.shell else {
            anyhow::bail!("a subagent needs the shell of the agent that launches it");
        };
        Finished::<Held<LLM>>::lease(shell.id_allocator())
    }
}

/// A run's brief: with working copies in its space, the first prompt says
/// where they are; for a read-only run without working copies, it names the
/// caller's read-only workspace directory directly.
fn run_prompt<'a>(
    prompt: &'a str,
    resumed: bool,
    working_copies: &[PathBuf],
    readonly_workspace: Option<&Path>,
) -> Cow<'a, str> {
    if resumed {
        Cow::Borrowed(prompt)
    } else if !working_copies.is_empty() {
        Cow::Owned(render(&SubagentBrief {
            working_copies,
            brief: prompt,
        }))
    } else if let Some(workspace_dir) = readonly_workspace {
        Cow::Owned(render(&ReadOnlySubagentBrief {
            workspace_dir,
            brief: prompt,
        }))
    } else {
        Cow::Borrowed(prompt)
    }
}

impl<LLM: LanguageModel + Clone + Sync + 'static> Tool for SubagentCommand<LLM> {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("subagent")
    }

    type Arguments = SubagentArgs;
    type Res = ToolResult;
    type Error = SubagentCallError;

    async fn call(&self, args: Self::Arguments, cx: ToolContext) -> Result<Self::Res, Self::Error> {
        self.run(args, cx)
            .await
            .map_err(|error| SubagentCallError(error.to_string()))
    }
}

/// A `subagent` call failed before it could return a tool result.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SubagentCallError(String);

impl<LLM: LanguageModel + Clone + 'static> SubagentCommand<LLM> {
    #[allow(clippy::too_many_lines)]
    async fn run(&self, args: SubagentArgs, cx: ToolContext) -> anyhow::Result<ToolResult> {
        let Some(started_by) = cx.identity() else {
            anyhow::bail!("the subagent command is called from an agent's tool call");
        };
        let call = args.call()?;
        match call {
            Call::Approve { id } => {
                return self.answer(started_by, id, Approval::Approved);
            }
            Call::Deny { id, reason } => {
                return self.answer(
                    started_by,
                    id,
                    Approval::Denied {
                        reason: reason
                            .map_or_else(|| "denied by its parent".to_string(), str::to_string),
                    },
                );
            }
            _ => {}
        }
        let caller = cx.working_dir().map(Path::new);
        let prompt = self.resolve_prompt(&args)?;
        // Hold the owning terminal launch's foreground window until this run
        // finishes or returns early with an approval request, so `background:
        // false` delegated runs wait synchronously under `timeout` instead of
        // auto-promoting mid-flight.
        let _foreground_hold = self
            .shell
            .as_ref()
            .zip(self.launch)
            .map(|(shell, launch)| shell.foreground_wait().hold(launch));
        let service = &self.service;
        let (ready, id) = self.acquire(call, &prompt, caller).await?;
        let lease = id.lease.clone();
        let resumed = id.resumed;
        let mut checkout = Checkout {
            finished: &service.finished,
            id: resumed.then(|| lease.to_string()),
        };

        // Where the committing worktrees stand before the run, since commits
        // are listed per run. A continued subagent goes back where it came
        // from when that fails.
        let ledger = match &ready {
            Ready::Continue(held) | Ready::External(held) => held.ledger.clone(),
            Ready::Fresh(pending) => pending.shell.commit_ledger(),
        };
        let mark: Option<CommitMark> = match &ledger {
            Some(ledger) => match ledger.mark().await {
                Ok(mark) => Some(mark),
                Err(error) => {
                    if let Ready::Continue(held) = ready {
                        checkout.id = None;
                        service.finished.store(lease, *held);
                    }
                    anyhow::bail!(
                        "cannot record where the subagent's worktrees stand before its run: {error}"
                    );
                }
            },
            None => None,
        };

        let name = match &ready {
            Ready::Continue(held) | Ready::External(held) => held.name.clone(),
            Ready::Fresh(pending) => pending.name.clone(),
        };
        let run = service.runs().start(started_by, &name, &prompt);
        let (usage, tracked) = service.settings.tracker.track(run.id());
        let mut held = match ready {
            Ready::Continue(mut held) => {
                if let Body::Agent(session) = &mut held.body {
                    session.credit_to(Some(usage));
                }
                *held
            }
            Ready::External(held) => *held,
            Ready::Fresh(pending) => self.build(*pending, run.identity(), usage),
        };
        let settings = &service.settings;
        // Where the granted and cloned worktrees stand before the run: the
        // report's diff is taken against it.
        let baseline = super::diff::baseline(&settings.git, held.diff_roots()).await;
        settings
            .work
            .record(WorkEvent::SubagentStarted(name.clone()));
        let card = self.cards.then(|| {
            RunCard::start(
                &settings.tracker,
                started_by.call().to_string(),
                name.clone(),
                prompt.clone(),
            )
        });
        let card_seed = self.cards.then(|| CardSeed {
            call_id: started_by.call().to_string(),
            prompt: prompt.clone(),
        });

        let prompt_text = run_prompt(
            &prompt,
            resumed,
            &held.working_copies,
            held.readonly_workspace.as_deref(),
        )
        .into_owned();
        let (done_tx, done_rx) = async_channel::bounded::<(RunOutcome, Held<LLM>)>(1);
        executor_core::Executor::spawn(&executor_core::DefaultExecutor, async move {
            let outcome = run.run(&mut held.body, &prompt_text).await;
            let _ = done_tx.try_send((outcome, held));
            drop(tracked);
        })
        .detach();

        // The turn stays free while a child waits on a decision: the request
        // reaches the caller as this call's result, and the run reports back
        // on the session when it ends.
        let awaited = futures_lite::future::or(
            async {
                match done_rx.recv().await {
                    Ok((outcome, held)) => Awaited::Done(outcome, held),
                    Err(_) => Awaited::Lost,
                }
            },
            async { Awaited::Approval(service.settings.approvals.wait_for(started_by).await) },
        )
        .await;

        let finish = Finish {
            service: service.clone(),
            name: name.clone(),
            lease: lease.clone(),
            ledger,
            mark,
            baseline,
            card_seed,
        };
        match awaited {
            Awaited::Done(outcome, held) => finish.report(held, outcome, card).await,
            Awaited::Approval(approval) => {
                // The call returns to answer: its card ends here while the
                // run's report back recreates one when it ends.
                if let Some(card) = card {
                    card.withdraw();
                }
                executor_core::Executor::spawn(&executor_core::DefaultExecutor, async move {
                    let Ok((outcome, held)) = done_rx.recv().await else {
                        return;
                    };
                    finish.deliver(held, outcome).await;
                })
                .detach();
                Ok(ToolResult::text(render(&super::report::ApprovalNeeded {
                    subagent: approval.child_name(),
                    id: approval.id(),
                    subject: approval.request().subject(),
                    reason: approval.request().reason(),
                })))
            }
            Awaited::Lost => {
                if let Some(card) = card {
                    card.withdraw();
                }
                anyhow::bail!("the subagent's run ended without a result")
            }
        }
    }
}

/// What a parked run's card is rebuilt from when its report lands.
struct CardSeed {
    call_id: String,
    prompt: String,
}

/// What a run's report shares between the path that waits on it and the one
/// delivering a parked run's result to its session.
struct Finish<LLM: LanguageModel + 'static> {
    service: Arc<SubagentService<LLM>>,
    name: String,
    lease: aither_core::IdLease,
    ledger: Option<CommitLedger>,
    mark: Option<CommitMark>,
    /// Where the granted and cloned worktrees stood before the run.
    baseline: Vec<super::diff::Baseline>,
    card_seed: Option<CardSeed>,
}

impl<LLM: LanguageModel + 'static> Finish<LLM> {
    /// Renders `outcome` into the call's result: jobs the run left are
    /// stopped, its commits are listed, a completed run's subagent is kept
    /// for continuation and its answer is redacted.
    async fn report(
        &self,
        held: Held<LLM>,
        outcome: RunOutcome,
        card: Option<RunCard<'_>>,
    ) -> anyhow::Result<ToolResult> {
        let settings = &self.service.settings;
        settings
            .work
            .record(WorkEvent::SubagentFinished(self.name.clone()));
        match &held.body {
            Body::Agent(session) => {
                let debug_owner = crate::debug::tool::debug_owner_for_identity(
                    settings.session_id.clone(),
                    Some(session.identity()),
                    || self.name.clone(),
                );
                settings.debug_broker.teardown_owner(&debug_owner).await;
                let stopped = session.stop_jobs().await;
                if stopped > 0 {
                    tracing::info!(subagent = %self.name, stopped, "Stopped background jobs left by a subagent");
                }
            }
            Body::External {
                shell,
                tui_registry,
                ..
            } => {
                let mut stopped = 0;
                if let Some(tui) = tui_registry {
                    stopped += tui.close_all().await;
                }
                if let Some(shell) = shell {
                    stopped += shell.jobs().kill_all().await;
                }
                if stopped > 0 {
                    tracing::info!(subagent = %self.name, stopped, "Stopped background jobs left by an external subagent");
                }
            }
        }
        // Whatever way the run ended, the commits it made and the diff it
        // left in its granted directories and working copies are reported.
        let commits = CommitListing::of(self.ledger.as_ref(), self.mark.as_ref()).await;
        let diffs = super::diff::diff(&settings.git, &self.baseline).await;
        let diff = (!diffs.is_empty()).then_some(diffs.as_slice());
        let working_copies = held.working_copies.clone();
        let space_outputs = if working_copies.is_empty() && !held.is_read_only() {
            if let Some(space) = held.space_dir().map(Path::to_path_buf)
                && has_space_deliverables(&space).await
            {
                Some(space)
            } else {
                None
            }
        } else {
            None
        };

        let failure = match outcome {
            RunOutcome::Completed { final_text } => {
                tracing::info!(subagent = %self.name, "Subagent completed");
                let alert = match &held.body {
                    Body::Agent(session) => session.idle_alert(),
                    Body::External { .. } => None,
                };
                let cache_bound = matches!(held.body, Body::Agent(_));
                let (tier, model) = (held.tier, held.model.clone());
                self.service.finished.store(self.lease.clone(), held);
                // What the run returns is output of its commands too: the
                // session's secrets are redacted from it, fail closed.
                let redactions = settings.redactor.current().await.map_err(|error| {
                    anyhow::anyhow!("failed to load the session's secrets: {error}")
                })?;
                let final_text = redactions.redact(&final_text);
                let text = render(&SubagentResult {
                    subagent: &self.name,
                    outcome: SubagentReport::Completed {
                        tier: tier.map(Tier::label),
                        model: model.as_deref(),
                        result: &final_text,
                        id: &self.lease,
                        cache_bound,
                        alert: alert.as_deref(),
                    },
                    commits: commits.as_ref(),
                    working_copies: &working_copies,
                    space_outputs: space_outputs.as_deref(),
                    diff,
                });
                if let Some(card) = card {
                    card.done(text.clone());
                }
                return Ok(ToolResult::text(text));
            }
            RunOutcome::Cancelled => {
                // The cancelled run left the agent mid-turn; it cannot be
                // continued.
                if let Some(card) = card {
                    card.withdraw();
                }
                tracing::info!(subagent = %self.name, "Subagent cancelled");
                return Ok(ToolResult::text(render(&SubagentResult {
                    subagent: &self.name,
                    outcome: SubagentReport::Cancelled,
                    commits: commits.as_ref(),
                    working_copies: &working_copies,
                    space_outputs: space_outputs.as_deref(),
                    diff,
                })));
            }
            RunOutcome::Failed { error } => error.to_string(),
            RunOutcome::Paused { pause } => format!("the run paused: {pause:?}"),
            RunOutcome::IterationLimit => {
                "the subagent kept calling tools past its iteration limit".to_string()
            }
            other => format!("the run ended unexpectedly: {other:?}"),
        };
        if let Some(card) = card {
            card.withdraw();
        }
        let history = match &held.body {
            Body::Agent(session) => session.recent_history(),
            Body::External { .. } => Vec::new(),
        };
        Err(anyhow::anyhow!(render(&SubagentError {
            subagent: &self.name,
            error: &failure,
            commits: commits.as_ref(),
            working_copies: &working_copies,
            space_outputs: space_outputs.as_deref(),
            history: &history,
        })))
    }

    /// Delivers a parked run's report to the session that launched it — the
    /// call already returned when its subagent asked for a decision, so the
    /// result arrives as hidden context that wakes the session.
    async fn deliver(self, held: Held<LLM>, outcome: RunOutcome) {
        let card = self.card_seed.as_ref().map(|seed| {
            RunCard::start(
                &self.service.settings.tracker,
                seed.call_id.clone(),
                self.name.clone(),
                seed.prompt.clone(),
            )
        });
        let result = self.report(held, outcome, card).await;
        let Some((prompts, session_id)) = self.service.settings.approvals.session() else {
            return;
        };
        let text = match &result {
            Ok(result) => result.as_text().unwrap_or_default().to_string(),
            Err(error) => format!("{error:#}"),
        };
        if let Err(error) = prompts
            .deliver_hidden(
                &session_id,
                render(&super::report::RunFinished {
                    subagent: &self.name,
                    report: &text,
                }),
            )
            .await
        {
            tracing::warn!(%error, subagent = %self.name, "failed to deliver a parked run's result");
        }
    }
}

/// Top-level entries inside a subagent's isolated space that are created and
/// managed by the harness rather than produced as deliverables.
///
/// `tmp` is intentionally not skipped: subagents write deliverables to
/// `$TMPDIR` (`tmp/`), so an empty `tmp/` reports no deliverables while any
/// file inside it does.
const FRAMEWORK_SPACE_ENTRIES: [&str; 6] = [
    ".gitconfig",
    ".stages",
    "tasks.md",
    "outputs",
    ".cache",
    ".config",
];

/// Synchronous walk backing [`has_space_deliverables`].
#[allow(
    clippy::disallowed_methods,
    reason = "runs inside blocking::unblock off the async executor"
)]
fn has_space_deliverables_sync(space: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(space) else {
        return false;
    };
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| FRAMEWORK_SPACE_ENTRIES.contains(&name))
        {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            dirs.push(entry.path());
        } else {
            return true;
        }
    }
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                dirs.push(entry.path());
            } else {
                return true;
            }
        }
    }
    false
}

/// Whether `space` contains any file outside harness-managed top-level entries.
async fn has_space_deliverables(space: &Path) -> bool {
    let space = space.to_path_buf();
    blocking::unblock(move || has_space_deliverables_sync(&space)).await
}

/// The `AGENTS.md` blocks a named subagent's context starts with: the
/// global rules and the files governing the directory it works in,
/// discovered as the main agent's runtime context discovers them.
async fn load_agents_md(global: Option<&Path>, root: &Path) -> AgentsMdBlocks {
    let (global, index) = futures_lite::future::zip(
        async move {
            match global {
                Some(path) => agents_md::load_global(path).await,
                None => None,
            }
        },
        agents_md::discover(root),
    )
    .await;
    build_agents_md_blocks(
        global.as_ref(),
        &index,
        &agents_md_source(Some(&root.display().to_string())),
        &[],
    )
}

impl<LLM: LanguageModel + Clone + Sync + 'static> CommandUsage for SubagentCommand<LLM> {
    /// The names a call can run at the moment of the call.
    async fn usage(&self) -> String {
        let subagents = self.lookup(None).resolvable().await;
        render(&SubagentUsage {
            subagents: &subagents,
            fork: FORK_DESCRIPTION,
            externals: self.settings().externals.described().collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A named subagent's context is built on the same blocks the main
    /// agent's is: the global rules and the file governing where it works,
    /// each fenced as repository instructions, and the nested files indexed
    /// under `project_rules`.
    #[tokio::test]
    async fn a_named_subagent_loads_global_and_worktree_agents_md() {
        let temp = tempfile::tempdir().expect("tempdir");
        let global = temp.path().join("AGENTS.md");
        std::fs::write(&global, "# Global rules\nAnswer plainly.").expect("global");
        let root = temp.path().join("worktree");
        std::fs::create_dir_all(root.join("docs")).expect("worktree");
        std::fs::write(root.join("AGENTS.md"), "# Project rules\nRun cargo test.")
            .expect("root AGENTS.md");
        std::fs::write(
            root.join("docs/AGENTS.md"),
            "# Docs rules\nKeep docs short.",
        )
        .expect("nested AGENTS.md");

        let blocks = load_agents_md(Some(&global), &root).await;

        let global_block = blocks.global().expect("the global block loads");
        assert!(global_block.is_repository_instructions());
        assert_eq!(global_block.source(), "~/.may/AGENTS.md");
        assert!(global_block.content().contains("Answer plainly."));

        let root_block = blocks.root().expect("the worktree block loads");
        assert!(root_block.is_repository_instructions());
        assert_eq!(
            root_block.source(),
            root.join("AGENTS.md").display().to_string()
        );
        assert!(root_block.content().contains("Run cargo test."));

        let rules = blocks.rules().expect("the project rules render");
        assert!(
            rules.contains("<project_rules>") && rules.contains("docs/AGENTS.md"),
            "{rules}"
        );
    }

    #[test]
    fn explore_indexed_instruction_renders_search_and_rag() {
        let search = render(&super::super::report::ExploreIndexed {
            search_cmd: "search",
        });
        assert!(search.contains("`search`"), "{search}");
        assert!(search.contains("`search \"<description>\"`"), "{search}");
        assert!(
            search.contains("`search --files \"<description>\"`"),
            "{search}"
        );

        let rag = render(&super::super::report::ExploreIndexed { search_cmd: "rag" });
        assert!(rag.contains("`rag`"), "{rag}");
        assert!(rag.contains("`rag \"<description>\"`"), "{rag}");
        assert!(rag.contains("`rag --files \"<description>\"`"), "{rag}");
    }

    #[test]
    fn read_only_run_prompt_names_workspace_without_commit_instructions() {
        let rendered = run_prompt(
            "Trace compaction retry flow",
            false,
            &[],
            Some(Path::new("/workspace/repo")),
        );
        assert!(
            rendered.contains("Workspace directory (read-only): /workspace/repo"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Trace compaction retry flow"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("commit your work"),
            "read-only subagent prompt must not ask to commit: {rendered}"
        );
    }

    #[tokio::test]
    async fn has_space_deliverables_skips_only_top_level_framework_entries() {
        let temp = tempfile::tempdir().expect("tempdir");
        let space = temp.path();

        // Empty space has no deliverables.
        assert!(!has_space_deliverables(space).await);

        // Framework-managed entries and an empty `tmp/` directory report false.
        std::fs::write(space.join(".gitconfig"), "[user]\nname = test\n").expect(".gitconfig");
        std::fs::write(space.join("tasks.md"), "").expect("tasks.md");
        for dir in [".stages", "outputs", ".cache/bun", ".config", "tmp"] {
            std::fs::create_dir_all(space.join(dir)).expect("framework dir");
        }
        std::fs::write(space.join("outputs/a.txt"), "overflow").expect("outputs file");
        std::fs::write(space.join(".stages/x"), "stage").expect("stages file");
        std::fs::write(space.join(".cache/y"), "cache").expect("cache file");
        std::fs::write(space.join(".config/z"), "config").expect("config file");
        assert!(
            !has_space_deliverables(space).await,
            "framework-only space with empty tmp/ must report false"
        );

        // A file directly in `space` counts as a deliverable.
        let root_file = space.join("foo.zig");
        std::fs::write(&root_file, "const x = 1;\n").expect("root file");
        assert!(
            has_space_deliverables(space).await,
            "file in space/foo.zig must report true"
        );
        std::fs::remove_file(root_file).expect("remove root file");
        assert!(!has_space_deliverables(space).await);

        // A file inside `tmp/` counts as a deliverable.
        let tmp_file = space.join("tmp/foo.zig");
        std::fs::write(&tmp_file, "const y = 2;\n").expect("tmp file");
        assert!(
            has_space_deliverables(space).await,
            "file in space/tmp/foo.zig must report true"
        );
        std::fs::remove_file(tmp_file).expect("remove tmp file");
        assert!(!has_space_deliverables(space).await);

        // Framework entry names nested inside `tmp/` are still deliverables.
        std::fs::create_dir_all(space.join("tmp/outputs")).expect("nested dir");
        std::fs::write(space.join("tmp/outputs/report.txt"), "data").expect("nested file");
        assert!(
            has_space_deliverables(space).await,
            "nested file under tmp/outputs must report true"
        );

        // Missing directory fails safely to false.
        assert!(!has_space_deliverables(&space.join("does-not-exist")).await);
    }
}
