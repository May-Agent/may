//! The session system prompt May assembles on aither's layout.
//!
//! Instruction blocks come first, one per concern, each rendered from its own
//! typed template under `templates/prompt/` and wrapped in a tag named after
//! its slot. External content (memory, the global `~/.may/AGENTS.md`, a
//! repository's `AGENTS.md`, the approved workspace directories) comes last, in aither's provenance-labelled
//! blocks whose boundary their content cannot close.
//!
//! [`RuntimeSystemContext`] holds every block May writes and reconciles them
//! into an [`aither_agent::Context`] each turn. Memory and `AGENTS.md` change
//! while the session runs, so they are aither live content
//! ([`aither_agent::Context::update_live`]): a change is announced as a diff
//! while the cached prefix stays warm, and reassembly folds the clean version
//! in.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use aither_agent::context::LiveContent;
use aither_agent::{ExternalContent, InstructionSlot};
use aither_core::llm::model::{Ability, Parameters};
use askama::Template;
use async_fs;

use super::may::{AgentEnvironment, MayAgentError};
use crate::agent::agents_md::{self, AgentsIndex, HandoffAgentDoc, RulesDocument};
use crate::config::{SshServerConfig, TimeZoneName};
use crate::network_policy::{CompiledNetworkPolicy, NetworkPolicyMode};
use crate::session::{ExecutionMode, SessionPaths, SessionPlanState};
use crate::skill::SkillManager;
use crate::terminal_commands::CoreCommandUsage;
use crate::workspace::{Workspace as MayWorkspace, WorkspaceDir as MayWorkspaceDir};

/// The slots of the blocks May writes, and the order of the whole prompt.
pub use may_protocol::context_tag::tag;
use may_protocol::edit_mode::EditMode;

/// Where memory lives as the shell sees it, the source label of its block.
const MEMORY_SOURCE: &str = "~/.may/memories/MEMORY.md";
/// The source label of the global rules block.
const GLOBAL_AGENTS_SOURCE: &str = "~/.may/AGENTS.md";
const PROFILE_MEMORIES_SOURCE: &str = "profile memories extracted from past sessions";
const WORKDIRS_SOURCE: &str = "approved workspace directories";
const HANDOFF_AGENTS_SOURCE: &str = "AGENTS.md files linked from the compaction handoff";

/// Every block May writes into a session's system prompt, and the sources it
/// re-reads each turn.
#[derive(Clone)]
pub struct RuntimeSystemContext {
    /// Instruction blocks fixed when the agent is built.
    instructions: BTreeMap<InstructionSlot, String>,
    profile_memories: Option<ExternalContent>,
    /// Whether `MEMORY.md` and extracted profile memories are enabled for this session.
    memory_enabled: bool,
    workdirs: Option<ExternalContent>,
    memory_path: PathBuf,
    /// Snapshot of every file under the memories directory; `None` until the
    /// first scan establishes a silent baseline.
    memories_snapshot: Option<HashMap<String, String>>,
    last_memory_content: String,
    /// The global rules file, re-read every turn.
    global_agents_path: Option<PathBuf>,
    agents_workdir: Option<PathBuf>,
    agents_root_source: String,
    agents: AgentsMdBlocks,
    handoff_agents: Vec<HandoffAgentDoc>,
    last_handoff: Option<String>,
}

impl RuntimeSystemContext {
    pub fn new(memory_path: PathBuf, memory_content: String) -> Self {
        Self {
            instructions: BTreeMap::new(),
            profile_memories: None,
            memory_enabled: true,
            workdirs: None,
            memory_path,
            memories_snapshot: None,
            last_memory_content: memory_content,
            global_agents_path: None,
            agents_workdir: None,
            agents_root_source: agents_md_source(None),
            agents: AgentsMdBlocks::default(),
            handoff_agents: Vec::new(),
            last_handoff: None,
        }
    }

    /// Sets the instruction block in `slot`, one of [`tag::MAY_INSTRUCTIONS`]
    /// other than `project_rules`.
    ///
    /// # Panics
    /// Panics on a slot May does not write this way: a mistake in the caller.
    pub fn with_instruction(mut self, slot: InstructionSlot, text: String) -> Self {
        assert!(
            tag::MAY_INSTRUCTIONS.contains(&slot) && slot != tag::PROJECT_RULES,
            "`{}` is not an instruction block May renders at build",
            slot.name()
        );
        self.instructions.insert(slot, text);
        self
    }

    /// Replaces the command table; the next [`reconcile`](Self::reconcile)
    /// announces the change.
    pub fn set_commands(&mut self, table: String) {
        self.instructions.insert(tag::COMMANDS, table);
    }

    /// Replaces the capabilities and skill catalog; the next
    /// [`reconcile`](Self::reconcile) announces any change without breaking the
    /// warm system prefix.
    pub fn set_capabilities(&mut self, capabilities: String) {
        self.instructions.insert(tag::CAPABILITIES, capabilities);
    }

    /// Replaces the environment block; the next [`reconcile`](Self::reconcile)
    /// announces any change without breaking the warm system prefix.
    pub fn set_environment(&mut self, environment: String) {
        self.instructions.insert(tag::ENVIRONMENT, environment);
    }

    /// Replaces or removes an optional instruction block; the next
    /// [`reconcile`](Self::reconcile) announces any change as live content.
    pub fn set_instruction_opt(&mut self, slot: InstructionSlot, text: Option<String>) {
        assert!(
            tag::MAY_INSTRUCTIONS.contains(&slot) && slot != tag::PROJECT_RULES,
            "`{}` is not a May-managed instruction block",
            slot.name()
        );
        match text {
            Some(value) => {
                self.instructions.insert(slot, value);
            }
            None => {
                self.instructions.remove(&slot);
            }
        }
    }

    /// Replaces or removes extracted profile memories; the next
    /// [`reconcile`](Self::reconcile) announces any change as live content.
    pub fn set_profile_memories(&mut self, memories: Option<ExternalContent>) {
        self.profile_memories = memories;
    }

    /// Replaces or removes approved workspace directories; the next
    /// [`reconcile`](Self::reconcile) announces any change as live content.
    pub fn set_workdirs(&mut self, workdirs: Option<ExternalContent>) {
        self.workdirs = workdirs;
    }

    pub fn with_profile_memories(mut self, memories: Option<ExternalContent>) -> Self {
        self.profile_memories = self.memory_enabled.then_some(memories).flatten();
        self
    }

    pub const fn with_memory_enabled(mut self, enabled: bool) -> Self {
        self.memory_enabled = enabled;
        self
    }

    /// Enables or disables memory blocks (`MEMORY.md` and profile memories);
    /// the next [`reconcile`](Self::reconcile) reconciles the live blocks.
    pub fn set_memory_enabled(&mut self, enabled: bool) {
        self.memory_enabled = enabled;
        if !enabled {
            self.profile_memories = None;
            self.last_memory_content.clear();
            self.memories_snapshot = None;
        }
    }

    pub fn with_workdirs(mut self, workdirs: Option<ExternalContent>) -> Self {
        self.workdirs = workdirs;
        self
    }

    pub fn with_agents_md(mut self, agents: AgentsMdBlocks) -> Self {
        self.agents = agents;
        self
    }

    /// Marks the launch directory `AGENTS.md` is discovered from, so
    /// [`Self::sync_live_files`] can rescan it every turn. `label` is the
    /// launch directory as the model sees it, when it sees the host path.
    pub fn with_agents_source(mut self, workdir: PathBuf, label: Option<&str>) -> Self {
        self.agents_workdir = Some(workdir);
        self.agents_root_source = agents_md_source(label);
        self
    }

    /// Marks the global rules file, so [`Self::sync_live_files`] re-reads it
    /// every turn.
    pub fn with_global_agents_source(mut self, path: PathBuf) -> Self {
        self.global_agents_path = Some(path);
        self
    }

    /// The source label of the launch directory's `AGENTS.md` block.
    pub fn agents_root_source(&self) -> &str {
        &self.agents_root_source
    }

    fn memory_block(&self) -> Option<ExternalContent> {
        self.memory_enabled
            .then(|| ExternalContent::data(MEMORY_SOURCE, self.last_memory_content.as_str()))
    }

    /// Brings the blocks of `context` to this state. A context no request
    /// has carried yet takes them as they are; a later one stages the
    /// difference and announces it once.
    pub fn reconcile(&self, context: &mut aither_agent::Context) {
        {
            let instructions = context.instructions_mut();
            for slot in &tag::MAY_INSTRUCTIONS {
                if *slot == tag::PROJECT_RULES || is_live_instruction(slot) {
                    continue;
                }
                match self.instructions.get(slot) {
                    Some(text) => instructions.insert(slot, text.clone()),
                    None => {
                        instructions.remove(slot);
                    }
                }
            }
        }
        for (content, slot) in LIVE_INSTRUCTIONS {
            context.update_live(content, |update| {
                update.instruction(slot, self.instructions.get(slot).cloned());
            });
        }
        context.update_live(&MEMORY_CONTENT, |update| {
            update.external(&tag::MEMORY, self.memory_block());
        });
        context.update_live(&PROFILE_MEMORIES_CONTENT, |update| {
            update.external(
                &tag::PROFILE_MEMORIES,
                self.memory_enabled
                    .then(|| self.profile_memories.clone())
                    .flatten(),
            );
        });
        context.update_live(&AGENTS_MD_CONTENT, |update| {
            update
                .instruction(&tag::PROJECT_RULES, self.agents.rules.clone())
                .external(&tag::GLOBAL_AGENTS_MD, self.agents.global.clone())
                .external(&tag::AGENTS_MD, self.agents.root.clone())
                .external(&tag::HANDOFF_AGENTS_MD, self.agents.handoff.clone());
        });
        context.update_live(&WORKDIRS_CONTENT, |update| {
            update.external(&tag::WORKSPACE_WORKDIRS, self.workdirs.clone());
        });
    }

    /// Refreshes the `AGENTS.md` blocks: re-reads the global rules, rescans
    /// the launch directory and, when the active handoff changed, reloads
    /// the `AGENTS.md` files it links to. The reconcile stages any difference
    /// with a diff alert, so the cached prefix stays warm until reassembly
    /// folds it in.
    #[cfg(test)]
    pub async fn sync_agents_md(&mut self, handoff: Option<&str>) {
        let workdir = self.agents_workdir.clone();
        let reload = handoff != self.last_handoff.as_deref();
        let global_fut = async {
            match &self.global_agents_path {
                Some(path) => agents_md::load_global(path).await,
                None => None,
            }
        };
        let index_fut = async {
            match &workdir {
                Some(dir) => agents_md::discover(dir).await,
                None => AgentsIndex::default(),
            }
        };
        let docs_fut = async {
            if !reload {
                return Vec::new();
            }
            match handoff {
                Some(markdown) => agents_md::load_referenced(markdown, workdir.as_deref()).await,
                None => Vec::new(),
            }
        };
        let ((global, index), docs) =
            futures_lite::future::zip(futures_lite::future::zip(global_fut, index_fut), docs_fut)
                .await;
        if reload {
            self.last_handoff = handoff.map(str::to_string);
            self.handoff_agents = docs;
        }
        self.agents = build_agents_md_blocks(
            global.as_ref(),
            &index,
            &self.agents_root_source,
            &self.handoff_agents,
        );
    }

    /// Refreshes both memory files and `AGENTS.md` blocks concurrently, then
    /// records any memory-file change alerts on `context`.
    pub async fn sync_live_files(
        &mut self,
        context: &mut aither_agent::Context,
        handoff: Option<&str>,
    ) {
        let memory_enabled = self.memory_enabled;
        let memory_path = self.memory_path.clone();
        let memory_fut = async move {
            if !memory_enabled {
                return None;
            }
            let index_fut = async {
                match async_fs::read_to_string(&memory_path).await {
                    Ok(index_text) => Some(index_text),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        Some(String::new())
                    }
                    Err(error) => {
                        tracing::error!(error = %error, "failed to read global memory file");
                        None
                    }
                }
            };
            let memories_dir = memory_path.parent().map(Path::to_path_buf);
            let scan_fut = async move {
                match memories_dir {
                    Some(dir) => Some(
                        blocking::unblock(move || {
                            let mut next = HashMap::new();
                            scan_memories_dir(&dir, &dir, &mut next);
                            next
                        })
                        .await,
                    ),
                    None => None,
                }
            };
            Some(futures_lite::future::zip(index_fut, scan_fut).await)
        };

        let workdir = self.agents_workdir.clone();
        let global_agents_path = self.global_agents_path.clone();
        let reload = handoff != self.last_handoff.as_deref();
        let agents_fut = async move {
            let global_fut = async {
                match &global_agents_path {
                    Some(path) => agents_md::load_global(path).await,
                    None => None,
                }
            };
            let index_fut = async {
                match &workdir {
                    Some(dir) => agents_md::discover(dir).await,
                    None => AgentsIndex::default(),
                }
            };
            let docs_fut = async {
                if !reload {
                    return Vec::new();
                }
                match handoff {
                    Some(markdown) => {
                        agents_md::load_referenced(markdown, workdir.as_deref()).await
                    }
                    None => Vec::new(),
                }
            };
            futures_lite::future::zip(futures_lite::future::zip(global_fut, index_fut), docs_fut)
                .await
        };

        let (memory_result, ((global, index), docs)) =
            futures_lite::future::zip(memory_fut, agents_fut).await;

        if let Some((index_content, scanned)) = memory_result {
            if let Some(content) = index_content {
                self.last_memory_content = content;
            }
            if let Some(next) = scanned {
                self.apply_memories_snapshot(context, next);
            }
        } else {
            self.last_memory_content.clear();
            self.memories_snapshot = None;
        }

        if reload {
            self.last_handoff = handoff.map(str::to_string);
            self.handoff_agents = docs;
        }
        self.agents = build_agents_md_blocks(
            global.as_ref(),
            &index,
            &self.agents_root_source,
            &self.handoff_agents,
        );
    }

    /// Re-read the memory index and watch the whole memories directory,
    /// alerting on changes to files this session has actually seen.
    #[cfg(test)]
    pub async fn sync_memory_content(&mut self, context: &mut aither_agent::Context) {
        if !self.memory_enabled {
            self.last_memory_content.clear();
            self.memories_snapshot = None;
            return;
        }
        match async_fs::read_to_string(&self.memory_path).await {
            Ok(index_content) => self.last_memory_content = index_content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.last_memory_content = String::new();
            }
            Err(error) => {
                tracing::error!(error = %error, "failed to read global memory file");
            }
        }

        let Some(memories_dir) = self.memory_path.parent().map(Path::to_path_buf) else {
            return;
        };
        let next = blocking::unblock(move || {
            let mut next = HashMap::new();
            scan_memories_dir(&memories_dir, &memories_dir, &mut next);
            next
        })
        .await;
        self.apply_memories_snapshot(context, next);
    }

    fn apply_memories_snapshot(
        &mut self,
        context: &mut aither_agent::Context,
        next: HashMap<String, String>,
    ) {
        let Some(snapshot) = self.memories_snapshot.replace(next) else {
            // First scan is a silent baseline: nothing counts as changed.
            return;
        };
        let current = self.memories_snapshot.as_ref().expect("just inserted");

        // A file counts as read only if a memory path reached the
        // conversation — changes to never-surfaced files stay silent.
        let mut seen = HashSet::new();
        for message in context.conversation_messages() {
            collect_memory_paths(message.content(), &mut seen);
        }

        let mut changes = Vec::new();
        for (rel, content) in current {
            if rel == "MEMORY.md" || !seen.contains(rel) {
                continue;
            }
            if snapshot.get(rel) != Some(content) {
                changes.push(format!("{rel} (modified)"));
            }
        }
        for rel in snapshot.keys() {
            if rel != "MEMORY.md" && !current.contains_key(rel) && seen.contains(rel) {
                changes.push(format!("{rel} (deleted)"));
            }
        }
        if !changes.is_empty() {
            changes.sort();
            context.push_alert(&MemoriesChanges { files: changes });
        }
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "synchronous memory directory scan runs inside blocking::unblock"
)]
fn scan_memories_dir(root: &Path, dir: &Path, out: &mut HashMap<String, String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            scan_memories_dir(root, &path, out);
        } else if let Ok(content) = std::fs::read_to_string(&path) {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, content);
        }
    }
}

/// Collect `memories/<relative>` path mentions out of a text.
fn collect_memory_paths(text: &str, out: &mut HashSet<String>) {
    let mut rest = text;
    while let Some(index) = rest.find("memories/") {
        let tail = &rest[index + "memories/".len()..];
        let end = tail
            .find(|c: char| !(c.is_alphanumeric() || matches!(c, '/' | '.' | '-' | '_')))
            .unwrap_or(tail.len());
        let rel = tail[..end].trim_end_matches(['.', '/']).to_string();
        if !rel.is_empty() && rel != "." {
            out.insert(rel);
        }
        rest = &tail[end..];
    }
}

/// Durable alert listing which files under `~/.may/memories/` changed.
#[derive(Template)]
#[template(path = "alert_memories_changes.txt", escape = "none")]
struct MemoriesChanges {
    files: Vec<String>,
}

/// Durable alert telling the agent the user fell asleep; `greet` is set in
/// the session that ran `/sleep`.
#[derive(Debug, Template)]
#[template(path = "alert_sleep.txt", escape = "none")]
pub struct SleepAlert {
    /// Whether the session ran `/sleep`.
    pub greet: bool,
}

/// Durable alert telling the agent the user woke and how.
#[derive(Debug, Template)]
#[template(path = "alert_wake.txt", escape = "none")]
pub struct WakeAlert {
    /// How the user woke.
    pub cause: crate::sleep::WakeCause,
}

impl SleepAlert {
    /// Renders the sleep alert text.
    ///
    /// # Panics
    /// Panics when the template fails to render.
    #[must_use]
    pub fn render_text(&self) -> String {
        self.render().expect("sleep alert template must render")
    }
}

impl WakeAlert {
    /// Renders the wake alert text.
    ///
    /// # Panics
    /// Panics when the template fails to render.
    #[must_use]
    pub fn render_text(&self) -> String {
        self.render().expect("wake alert template must render")
    }
}

/// The profile persona overlay, announced when it changes mid-session.
const PERSONA_CONTENT: LiveContent = LiveContent::new("The profile persona", "persona_diff");

/// The capabilities block and skill catalog, announced when skills or
/// hosted tool capabilities change mid-session.
const CAPABILITIES_CONTENT: LiveContent =
    LiveContent::new("The skill catalog and capabilities", "skills_diff");

/// The table of the commands a script can call, announced when a command is
/// added or removed mid-session.
const COMMANDS_CONTENT: LiveContent = LiveContent::new("The command table", "commands_diff");

/// The execution environment and configured SSH servers, announced when
/// servers or the model change mid-session.
const ENVIRONMENT_CONTENT: LiveContent = LiveContent::new("The environment", "environment_diff");

/// The work instructions, announced when `memory_off` or mode changes mid-session.
const WORK_CONTENT: LiveContent = LiveContent::new("The work instructions", "work_diff");

/// The permissions block (secrets and network policy), announced when it
/// changes mid-session.
const PERMISSIONS_CONTENT: LiveContent = LiveContent::new("The permissions", "permissions_diff");

/// The time and location block, announced when timezone, location or hosted
/// search availability changes mid-session.
const TIME_CONTENT: LiveContent = LiveContent::new("The time and location context", "time_diff");

/// The configured languages block, announced when languages change
/// mid-session.
const LANGUAGES_CONTENT: LiveContent =
    LiveContent::new("The configured languages", "languages_diff");

/// The plan-mode instructions, announced when plan state changes mid-session.
const PLAN_MODE_CONTENT: LiveContent = LiveContent::new("The plan mode", "plan_mode_diff");

/// The orchestrator-mode instructions, announced when execution mode changes mid-session.
const ORCHESTRATOR_MODE_CONTENT: LiveContent =
    LiveContent::new("The orchestrator mode", "orchestrator_mode_diff");

/// The fusion-mode role contract, announced when execution mode changes mid-session.
const FUSION_MODE_CONTENT: LiveContent = LiveContent::new("The fusion mode", "fusion_mode_diff");

/// All instruction slots synced as live content so mid-session changes keep
/// the cached prefix warm until reassembly.
const LIVE_INSTRUCTIONS: &[(&LiveContent, InstructionSlot)] = &[
    (&PERSONA_CONTENT, tag::PROFILE_PERSONA),
    (&ENVIRONMENT_CONTENT, tag::ENVIRONMENT),
    (&CAPABILITIES_CONTENT, tag::CAPABILITIES),
    (&COMMANDS_CONTENT, tag::COMMANDS),
    (&WORK_CONTENT, tag::WORK),
    (&PERMISSIONS_CONTENT, tag::PERMISSIONS),
    (&TIME_CONTENT, tag::TIME),
    (&LANGUAGES_CONTENT, tag::LANGUAGES),
    (&PLAN_MODE_CONTENT, tag::PLAN_MODE),
    (&ORCHESTRATOR_MODE_CONTENT, tag::ORCHESTRATOR_MODE),
    (&FUSION_MODE_CONTENT, tag::FUSION_MODE),
];

fn is_live_instruction(slot: &InstructionSlot) -> bool {
    LIVE_INSTRUCTIONS.iter().any(|(_, live)| live == slot)
}

/// The memory index, announced by name when it changes mid-session.
const MEMORY_CONTENT: LiveContent = LiveContent::new("MEMORY.md", "memory_diff");

/// Extracted profile memories, announced when they change mid-session.
const PROFILE_MEMORIES_CONTENT: LiveContent =
    LiveContent::new("The profile memories", "profile_memories_diff");

/// Approved workspace directories, announced when workdirs change mid-session.
const WORKDIRS_CONTENT: LiveContent =
    LiveContent::new("The approved workspace directories", "workdirs_diff");

/// The `AGENTS.md` blocks (the rules on how to treat them, the global rules,
/// the launch directory's own file and the files the handoff linked),
/// announced together when any of them changes mid-session.
const AGENTS_MD_CONTENT: LiveContent = LiveContent::new("The AGENTS.md files", "agents_md_diff");

/// The blocks the global rules and a launch directory's `AGENTS.md` files
/// produce.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentsMdBlocks {
    /// How to treat the files: the nested list, a cut file, handoff links.
    rules: Option<String>,
    /// The global rules, `~/.may/AGENTS.md`.
    global: Option<ExternalContent>,
    /// The launch directory's own `AGENTS.md`.
    root: Option<ExternalContent>,
    /// The `AGENTS.md` files the compaction handoff linked.
    handoff: Option<ExternalContent>,
}

impl AgentsMdBlocks {
    /// The `<project_rules>` instruction text; `None` when no file was found.
    #[must_use]
    pub fn rules(&self) -> Option<&str> {
        self.rules.as_deref()
    }

    /// The global rules block, `~/.may/AGENTS.md`.
    #[must_use]
    pub const fn global(&self) -> Option<&ExternalContent> {
        self.global.as_ref()
    }

    /// The discovery root's own `AGENTS.md` block.
    #[must_use]
    pub const fn root(&self) -> Option<&ExternalContent> {
        self.root.as_ref()
    }
}

/// The source label of the launch directory's `AGENTS.md` block.
pub fn agents_md_source(launch_dir: Option<&str>) -> String {
    launch_dir.map_or_else(
        || "AGENTS.md of the launch directory".to_string(),
        |dir| Path::new(dir).join("AGENTS.md").display().to_string(),
    )
}

#[derive(Template)]
#[template(path = "prompt/project_rules.md", escape = "none")]
struct ProjectRulesTemplate<'a> {
    global_truncated: bool,
    truncated_root: Option<&'a str>,
    nested: &'a [String],
    extra_nested: usize,
}

#[derive(Template)]
#[template(path = "prompt/handoff_agents.md", escape = "none")]
struct HandoffAgentsTemplate<'a> {
    documents: &'a [HandoffAgentDoc],
}

/// Builds the `AGENTS.md` blocks from the global rules, the launch-directory
/// scan and the documents the active compaction handoff linked;
/// `root_source` labels the launch directory's own file.
pub fn build_agents_md_blocks(
    global: Option<&RulesDocument>,
    index: &AgentsIndex,
    root_source: &str,
    handoff_documents: &[HandoffAgentDoc],
) -> AgentsMdBlocks {
    if global.is_none()
        && index.root_document.is_none()
        && index.nested.is_empty()
        && handoff_documents.is_empty()
    {
        return AgentsMdBlocks::default();
    }
    let rules = ProjectRulesTemplate {
        global_truncated: global.is_some_and(|document| document.truncated),
        truncated_root: (index.root_document.is_some() && index.root_truncated)
            .then_some(root_source),
        nested: &index.nested,
        extra_nested: index.extra_nested,
    }
    .render()
    .unwrap_or_else(|error| panic!("failed to render project rules: {error}"));
    let handoff = (!handoff_documents.is_empty()).then(|| {
        let content = HandoffAgentsTemplate {
            documents: handoff_documents,
        }
        .render()
        .unwrap_or_else(|error| panic!("failed to render handoff AGENTS.md: {error}"));
        ExternalContent::repository_instructions(HANDOFF_AGENTS_SOURCE, content)
    });
    AgentsMdBlocks {
        rules: Some(rules),
        global: global.map(|document| {
            ExternalContent::repository_instructions(GLOBAL_AGENTS_SOURCE, &document.content)
        }),
        root: index
            .root_document
            .as_ref()
            .map(|document| ExternalContent::repository_instructions(root_source, document)),
        handoff,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BrowserContextState {
    Enabled,
    Disabled,
}

impl BrowserContextState {
    const fn enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

#[derive(Template)]
#[template(path = "prompt/browser.md", escape = "none")]
struct BrowserTemplate {
    state: BrowserContextState,
    cdp_endpoint: Option<String>,
    non_interactive: bool,
}

pub fn build_browser_context(
    enabled: bool,
    cdp_endpoint: Option<&str>,
    non_interactive: bool,
) -> String {
    let state = if enabled {
        BrowserContextState::Enabled
    } else {
        BrowserContextState::Disabled
    };
    BrowserTemplate {
        state,
        cdp_endpoint: cdp_endpoint.map(str::to_string),
        non_interactive,
    }
    .render()
    .unwrap_or_else(|error| panic!("failed to render browser context: {error}"))
}

#[derive(Template)]
#[template(path = "prompt/identity.md", escape = "none")]
struct IdentityTemplate {
    non_interactive: bool,
}

/// The identity section: who the agent is, the operating mode, and whether
/// interactive user prompts are available.
pub fn build_identity(non_interactive: bool) -> String {
    IdentityTemplate { non_interactive }
        .render()
        .unwrap_or_else(|error| panic!("failed to render identity: {error}"))
}

#[derive(Template)]
#[template(path = "prompt/profile_persona.md", escape = "none")]
struct ProfilePersonaTemplate<'a> {
    persona: &'a str,
}

/// The profile's own persona, which the user wrote.
pub fn build_profile_persona(persona: &str) -> String {
    ProfilePersonaTemplate { persona }
        .render()
        .unwrap_or_else(|error| panic!("failed to render profile persona: {error}"))
}

/// The home environment as the environment and permissions sections state it.
enum HomeEnvironment {
    /// The user's own machine, under the sandbox.
    Local {
        os: &'static str,
        /// The user's home directory, which `~` does not point to.
        host_home: Option<String>,
    },
    /// A managed container.
    Container,
}

impl HomeEnvironment {
    fn of(environment: &AgentEnvironment) -> Self {
        match environment {
            AgentEnvironment::Local => Self::Local {
                os: host_operating_system_label(),
                host_home: Some(
                    crate::config::MayConfig::home_dir()
                        .expect(
                            "the home directory resolved when the session directory was derived",
                        )
                        .display()
                        .to_string(),
                ),
            },
            AgentEnvironment::Container { .. } => Self::Container,
        }
    }

    const fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }
}

/// The remote hosts attached to the session; never empty, so the
/// multi-environment text renders only while one is connected.
struct RemoteHosts(Vec<SshServerConfig>);

impl RemoteHosts {
    fn connected(hosts: Vec<SshServerConfig>) -> Option<Self> {
        (!hosts.is_empty()).then_some(Self(hosts))
    }

    fn hosts(&self) -> &[SshServerConfig] {
        &self.0
    }
}

#[derive(Template)]
#[template(path = "prompt/environment.md", escape = "none")]
struct EnvironmentTemplate<'a> {
    model_id: &'a str,
    home: HomeEnvironment,
    non_interactive: bool,
    modalities: Vec<&'static str>,
    remote: Option<RemoteHosts>,
}

/// The inputs a model takes natively, as the environment section names them.
fn native_inputs(model_info: Option<&aither_models::ModelEntry>) -> Vec<&'static str> {
    let Some(info) = model_info else {
        return Vec::new();
    };
    [
        (Ability::Vision, "images"),
        (Ability::Audio, "audio"),
        (Ability::Video, "video"),
        (Ability::Pdf, "PDFs"),
    ]
    .into_iter()
    .filter(|(ability, _)| info.has_ability(*ability))
    .map(|(_, name)| name)
    .collect()
}

/// The environment section: where the agent runs, the layout of the session
/// directory (omitting `artifacts/` in non-interactive sessions) and the remote
/// hosts while any is connected. It refers to the session directory by role;
/// [`build_session`] holds the path.
pub fn build_environment(
    model_id: &str,
    environment: &AgentEnvironment,
    model_info: Option<&aither_models::ModelEntry>,
    remote_hosts: Vec<SshServerConfig>,
    non_interactive: bool,
) -> String {
    EnvironmentTemplate {
        model_id,
        home: HomeEnvironment::of(environment),
        non_interactive,
        modalities: native_inputs(model_info),
        remote: RemoteHosts::connected(remote_hosts),
    }
    .render()
    .unwrap_or_else(|error| panic!("failed to render environment: {error}"))
}

#[derive(Template)]
#[template(path = "prompt/session.md", escape = "none")]
struct SessionTemplate<'a> {
    session_dir: String,
    launch_dir: Option<String>,
    readonly_checkout: Option<String>,
    remote_repository: Option<&'a str>,
    issue_repository: Option<&'a str>,
    indexed_search_command: Option<&'a str>,
}

/// The session section, where the values only this session has are stated:
/// its directory, the launch directory, the optional read-only daemon checkout,
/// the remote forge repository, the issue repository and whether indexed code
/// search is ready for this session's repository.
pub fn build_session(
    environment: &AgentEnvironment,
    session_paths: &SessionPaths,
    launch_dir: Option<String>,
    readonly_checkout: Option<String>,
    remote_repository: Option<&str>,
    issue_backend: &crate::issue::IssueBackendInfo,
    indexed_search_command: Option<&str>,
) -> String {
    SessionTemplate {
        session_dir: sandbox_visible_path(environment, session_paths, session_paths.root()),
        launch_dir,
        readonly_checkout,
        remote_repository,
        issue_repository: issue_backend.repository.as_deref(),
        indexed_search_command,
    }
    .render()
    .unwrap_or_else(|error| panic!("failed to render session: {error}"))
}

#[derive(Template)]
#[template(path = "prompt/terminal.md", escape = "none")]
struct TerminalTemplate {
    /// Whether scripts run in the managed bash.
    managed_bash: bool,
    /// Active file-editing mode (`patch`, `hashline`, or `hybrid`).
    edit_mode: EditMode,
}

/// The terminal section: how to run commands.
pub fn build_terminal(environment: &AgentEnvironment, edit_mode: EditMode) -> String {
    TerminalTemplate {
        managed_bash: crate::command_policy::runs_managed_bash(matches!(
            environment,
            AgentEnvironment::Container { .. }
        )),
        edit_mode,
    }
    .render()
    .unwrap_or_else(|error| panic!("failed to render terminal: {error}"))
}

struct CommandRow {
    name: String,
    description: String,
}

impl CommandRow {
    /// A row of the table: a name and its one-line description, without the
    /// full stop that closes it.
    fn new(name: &str, description: &str) -> Self {
        Self {
            name: name.to_string(),
            description: description.trim_end().trim_end_matches('.').to_string(),
        }
    }
}

#[derive(Template)]
#[template(path = "commands.txt", escape = "none")]
struct CommandTableTemplate {
    commands: Vec<CommandRow>,
}

/// The table of the commands a script can call: the ones registered by name
/// with their descriptions, then the tools of every command set as they are
/// now, so a tool an MCP server added mid-session is announced.
pub fn build_commands(
    descriptions: &[(String, String)],
    sets: &[crate::ipc::AnyCommandSet],
) -> String {
    let mut commands: Vec<CommandRow> = descriptions
        .iter()
        .map(|(name, description)| CommandRow::new(name, description))
        .collect();
    for definition in sets.iter().flat_map(crate::ipc::AnyCommandSet::definitions) {
        if commands.iter().all(|row| row.name != definition.name()) {
            commands.push(CommandRow::new(definition.name(), definition.description()));
        }
    }
    CommandTableTemplate { commands }
        .render()
        .unwrap_or_else(|error| panic!("failed to render commands: {error}"))
}

#[derive(Template)]
#[template(path = "languages.txt", escape = "none")]
struct LanguagesTemplate<'a> {
    communication: &'a str,
    working: &'a str,
}

/// The languages section: set when the session has a communication language.
pub fn build_languages(languages: &crate::harness::language::Languages) -> Option<String> {
    let communication = languages.communication()?;
    Some(
        LanguagesTemplate {
            communication: communication.name(),
            working: languages.working().name(),
        }
        .render()
        .unwrap_or_else(|error| panic!("failed to render languages: {error}")),
    )
}

/// The prepared-tools section of the home environment's catalog.
///
/// # Errors
/// Fails when the catalog does not render.
pub fn build_prepared_tools(
    catalog: &crate::tools::ToolCatalog,
    edit_mode: EditMode,
) -> Result<String, MayAgentError> {
    Ok(catalog.render(edit_mode)?)
}

#[derive(Template)]
#[template(path = "prompt/efficiency.md", escape = "none")]
struct EfficiencyTemplate {
    /// Active file-editing mode (`patch`, `hashline`, or `hybrid`).
    edit_mode: EditMode,
}

/// The efficiency section: concurrent calls, the cheapest search, `explore`.
pub fn build_efficiency(edit_mode: EditMode) -> String {
    EfficiencyTemplate { edit_mode }
        .render()
        .unwrap_or_else(|error| panic!("failed to render efficiency: {error}"))
}

#[derive(Template)]
#[template(path = "prompt/editing.md", escape = "none")]
struct EditingTemplate {
    /// Active file-editing mode (`patch`, `hashline`, or `hybrid`).
    edit_mode: EditMode,
}

/// The editing section: how to choose between `ast-grep`, `sed -i`, and
/// `apply_patch`/`edit`.
pub fn build_editing(edit_mode: EditMode) -> String {
    EditingTemplate { edit_mode }
        .render()
        .unwrap_or_else(|error| panic!("failed to render editing: {error}"))
}

struct CatalogSkill {
    dir_name: String,
    name: String,
    description: String,
}

struct CatalogSubagent {
    id: String,
    description: String,
}

#[derive(Template)]
#[template(path = "prompt/capabilities.md", escape = "none")]
struct CapabilitiesTemplate {
    has_truman_websearch: bool,
    has_hosted_web_search: bool,
    has_hosted_web_fetch: bool,
    has_browser_command: bool,
    skills: Vec<CatalogSkill>,
    subagents: Vec<CatalogSubagent>,
    core_commands: Vec<CoreCommandUsage>,
}

/// The capabilities section: how commands run, the skills and the
/// subagents. aither lists the commands themselves in its live command
/// table; `commands` are the ones registered by name, which decide what the
/// section says about them.
///
/// # Errors
/// Fails when the skills directory cannot be read.
pub async fn build_capabilities(
    commands: &[(String, String)],
    core_commands: &[CoreCommandUsage],
    request_parameters: &Parameters,
    skills_dir: &Path,
    offline: bool,
    has_truman_websearch: bool,
) -> Result<String, MayAgentError> {
    let has_browser_command = commands.iter().any(|(name, _)| name == "browser");

    let skills = SkillManager::from_skills_dir(skills_dir.to_path_buf())
        .list_skills()
        .await
        .map_err(|error| {
            MayAgentError::Sandbox(format!("failed to load skill prompt metadata: {error}"))
        })?
        .into_iter()
        .filter(|skill| {
            skill
                .requires_command
                .as_deref()
                .is_none_or(|required| commands.iter().any(|(name, _)| name == required))
        })
        .map(|skill| CatalogSkill {
            dir_name: skill.dir_name,
            name: skill.name,
            description: skill.description,
        })
        .collect::<Vec<_>>();

    let can_web_research =
        !offline || has_truman_websearch || request_parameters.hosted_web_search();
    let mut subagents: Vec<CatalogSubagent> = crate::bundle::Bundle::subagent_definitions()
        .into_iter()
        .filter(|definition| can_web_research || definition.name != "research")
        .map(|definition| CatalogSubagent {
            id: definition.name,
            description: definition.description,
        })
        .collect();
    subagents.push(CatalogSubagent {
        id: "fork".to_string(),
        description: "Continues your own context on your model; use it for work that depends on what you have read and decided".to_string(),
    });
    subagents.sort_by(|left, right| left.id.cmp(&right.id));

    CapabilitiesTemplate {
        has_truman_websearch,
        has_hosted_web_search: request_parameters.hosted_web_search(),
        has_hosted_web_fetch: request_parameters.hosted_web_fetch(),
        has_browser_command,
        skills,
        subagents,
        core_commands: core_commands.to_vec(),
    }
    .render()
    .map_err(|error| MayAgentError::Sandbox(format!("failed to render capabilities: {error}")))
}

#[derive(Template)]
#[template(path = "prompt/work.md", escape = "none")]
struct WorkTemplate<'a> {
    issue_backend_name: &'a str,
    works_in_clone: bool,
    memory_enabled: bool,
    non_interactive: bool,
}

/// The work section: issues, PRs, `tasks.md`, interactive deliverables
/// (`artifacts/` when interactive) and (when enabled) memory. The issue
/// repository is the session's, so the session section names it.
/// `works_in_clone` is whether the session has a repository clone, the only
/// place code lands through `pr`.
pub fn build_work(
    issue_backend: &crate::issue::IssueBackendInfo,
    works_in_clone: bool,
    memory_enabled: bool,
    non_interactive: bool,
) -> String {
    WorkTemplate {
        issue_backend_name: issue_backend.name,
        works_in_clone,
        memory_enabled,
        non_interactive,
    }
    .render()
    .unwrap_or_else(|error| panic!("failed to render work: {error}"))
}

/// A network policy as the permissions section states it.
enum NetworkRestriction {
    Offline,
    Only(Vec<String>),
    Except(Vec<String>),
}

impl NetworkRestriction {
    fn of(policy: &CompiledNetworkPolicy) -> Option<Self> {
        let hosts = || policy.hosts().to_vec();
        match policy.mode() {
            NetworkPolicyMode::Disabled => None,
            NetworkPolicyMode::Restricted => Some(Self::Offline),
            NetworkPolicyMode::AllowList => Some(Self::Only(hosts())),
            NetworkPolicyMode::DenyList => Some(Self::Except(hosts())),
        }
    }
}

#[derive(Template)]
#[template(path = "prompt/permissions.md", escape = "none")]
struct PermissionsTemplate<'a> {
    home: HomeEnvironment,
    non_interactive: bool,
    secret_names: Vec<&'a str>,
    network: Option<NetworkRestriction>,
}

/// The permissions and safety section: what the agent may write, escalation
/// (when interactive), untrusted text and stored secrets.
pub fn build_permissions(
    environment: &AgentEnvironment,
    non_interactive: bool,
    secret_names: Vec<&str>,
    network_policy: Option<&CompiledNetworkPolicy>,
) -> String {
    PermissionsTemplate {
        home: HomeEnvironment::of(environment),
        non_interactive,
        secret_names,
        network: network_policy.and_then(NetworkRestriction::of),
    }
    .render()
    .unwrap_or_else(|error| panic!("failed to render permissions: {error}"))
}

#[derive(Template)]
#[template(path = "prompt/harness.md", escape = "none")]
struct HarnessTemplate;

/// The harness section: each mechanism and how to work with it.
pub fn build_harness() -> String {
    HarnessTemplate
        .render()
        .unwrap_or_else(|error| panic!("failed to render harness: {error}"))
}

#[derive(Template)]
#[template(path = "prompt/evidence.md", escape = "none")]
struct EvidenceTemplate;

/// The evidence section: alerts as facts, causes with their output.
pub fn build_evidence() -> String {
    EvidenceTemplate
        .render()
        .unwrap_or_else(|error| panic!("failed to render evidence: {error}"))
}

#[derive(Template)]
#[template(path = "prompt/time.md", escape = "none")]
struct TimeTemplate<'a> {
    has_hosted_web_search: bool,
    timezone: &'a TimeZoneName,
    location: Option<&'a crate::location::LocationInfo>,
}

/// The time section: the knowledge cutoff, the user's timezone and, for a
/// location-aware profile, where the user probably is.
pub fn build_time(
    request_parameters: &Parameters,
    timezone: &TimeZoneName,
    location: Option<&crate::location::LocationInfo>,
) -> String {
    TimeTemplate {
        has_hosted_web_search: request_parameters.hosted_web_search(),
        timezone,
        location,
    }
    .render()
    .unwrap_or_else(|error| panic!("failed to render time: {error}"))
}

#[derive(Template)]
#[template(path = "prompt/subagent/reporting.md", escape = "none")]
struct SubagentReportingTemplate;

/// The reporting section of a subagent's instructions: it answers to the
/// agent that launched it, through `send_message` mid-task and through its
/// last turn response as the report.
pub fn build_subagent_reporting() -> String {
    SubagentReportingTemplate
        .render()
        .unwrap_or_else(|error| panic!("failed to render subagent reporting: {error}"))
}

#[derive(Template)]
#[template(path = "prompt/subagent/environment.md", escape = "none")]
struct SubagentEnvironmentTemplate {
    home: HomeEnvironment,
    remote: Option<RemoteHosts>,
}

/// The environment section of a subagent's instructions: its own working
/// directory, never the session's.
pub fn build_subagent_environment(
    environment: &AgentEnvironment,
    remote_hosts: Vec<SshServerConfig>,
) -> String {
    SubagentEnvironmentTemplate {
        home: HomeEnvironment::of(environment),
        remote: RemoteHosts::connected(remote_hosts),
    }
    .render()
    .unwrap_or_else(|error| panic!("failed to render subagent environment: {error}"))
}

#[derive(Template)]
#[template(path = "prompt/subagent/terminal.md", escape = "none")]
struct SubagentTerminalTemplate {
    managed_bash: bool,
    edit_mode: EditMode,
}

/// The terminal section of a subagent's instructions.
pub fn build_subagent_terminal(environment: &AgentEnvironment, edit_mode: EditMode) -> String {
    SubagentTerminalTemplate {
        managed_bash: crate::command_policy::runs_managed_bash(matches!(
            environment,
            AgentEnvironment::Container { .. }
        )),
        edit_mode,
    }
    .render()
    .unwrap_or_else(|error| panic!("failed to render subagent terminal: {error}"))
}

#[derive(Template)]
#[template(path = "prompt/subagent/permissions.md", escape = "none")]
struct SubagentPermissionsTemplate<'a> {
    home: HomeEnvironment,
    non_interactive: bool,
    secret_names: Vec<&'a str>,
    network: Option<NetworkRestriction>,
}

/// The permissions section of a subagent's instructions: escalation asks
/// the agent that launched it when interactive, and is unavailable in
/// non-interactive sessions.
pub fn build_subagent_permissions(
    environment: &AgentEnvironment,
    non_interactive: bool,
    secret_names: Vec<&str>,
    network_policy: Option<&CompiledNetworkPolicy>,
) -> String {
    SubagentPermissionsTemplate {
        home: HomeEnvironment::of(environment),
        non_interactive,
        secret_names,
        network: network_policy.and_then(NetworkRestriction::of),
    }
    .render()
    .unwrap_or_else(|error| panic!("failed to render subagent permissions: {error}"))
}

#[derive(Template)]
#[template(path = "prompt/subagent/evidence.md", escape = "none")]
struct SubagentEvidenceTemplate;

/// The evidence section of a subagent's instructions.
pub fn build_subagent_evidence() -> String {
    SubagentEvidenceTemplate
        .render()
        .unwrap_or_else(|error| panic!("failed to render subagent evidence: {error}"))
}

#[derive(Template)]
#[template(path = "prompt/subagent/time.md", escape = "none")]
struct SubagentTimeTemplate {
    has_hosted_web_search: bool,
}

/// The time section of a subagent's instructions: UTC, never the user's
/// timezone.
pub fn build_subagent_time(request_parameters: &Parameters) -> String {
    SubagentTimeTemplate {
        has_hosted_web_search: request_parameters.hosted_web_search(),
    }
    .render()
    .unwrap_or_else(|error| panic!("failed to render subagent time: {error}"))
}

/// Inputs used to render the instruction blocks shared by every named subagent.
pub struct SubagentInstructionsInput<'a> {
    /// Execution environment (local sandbox or container).
    pub environment: &'a AgentEnvironment,
    /// Whether the parent session runs non-interactively (`unsafe` unavailable).
    pub non_interactive: bool,
    /// Connected SSH hosts reachable via `terminal` `location`.
    pub remote_hosts: Vec<SshServerConfig>,
    /// Active file-editing mode (`patch`, `hashline`, or `hybrid`).
    pub edit_mode: EditMode,
    /// Rendered `<prepared_tools>` block, when available.
    pub prepared_tools: Option<String>,
    /// Names of stored secrets available as environment variables.
    pub secret_names: Vec<&'a str>,
    /// Active outbound network restriction policy, if any.
    pub network_policy: Option<&'a CompiledNetworkPolicy>,
    /// Model request parameters (hosted search/fetch capabilities).
    pub request_parameters: &'a Parameters,
}

/// The instruction blocks every named subagent's context starts with, after
/// its definition's own prompt: the parent contract first, then the same
/// mechanisms the main agent works under, scoped to an agent that reports
/// to its parent and never to the user.
pub fn build_subagent_instructions(input: SubagentInstructionsInput<'_>) -> Vec<String> {
    let mut blocks = vec![
        build_subagent_reporting(),
        build_harness(),
        build_subagent_evidence(),
        build_subagent_environment(input.environment, input.remote_hosts),
        build_subagent_terminal(input.environment, input.edit_mode),
        build_editing(input.edit_mode),
    ];
    if let Some(prepared_tools) = input.prepared_tools {
        blocks.push(prepared_tools);
    }
    blocks.push(build_subagent_permissions(
        input.environment,
        input.non_interactive,
        input.secret_names,
        input.network_policy,
    ));
    blocks.push(build_subagent_time(input.request_parameters));
    blocks
}

/// A planning phase that adds a section.
enum PlanPhase {
    Draft,
    Approved,
}

#[derive(Template)]
#[template(path = "prompt/plan_mode.md", escape = "none")]
struct PlanModeTemplate {
    phase: PlanPhase,
}

pub fn build_plan_mode_context(plan_state: SessionPlanState) -> Option<String> {
    let phase = match plan_state {
        SessionPlanState::Disabled => return None,
        SessionPlanState::Draft => PlanPhase::Draft,
        SessionPlanState::Approved => PlanPhase::Approved,
    };
    Some(
        PlanModeTemplate { phase }
            .render()
            .unwrap_or_else(|error| panic!("failed to render plan mode: {error}")),
    )
}

#[derive(Template)]
#[template(path = "prompt/orchestrator_mode.md", escape = "none")]
struct OrchestratorModeTemplate;

/// Renders `<orchestrator_mode>` when `execution_mode` is
/// [`ExecutionMode::Orchestrator`]; `None` for other modes.
#[must_use]
pub fn build_orchestrator_mode_context(execution_mode: &ExecutionMode) -> Option<String> {
    match execution_mode {
        ExecutionMode::Standard | ExecutionMode::Fusion { .. } => None,
        ExecutionMode::Orchestrator => Some(
            OrchestratorModeTemplate
                .render()
                .unwrap_or_else(|error| panic!("failed to render orchestrator mode: {error}")),
        ),
    }
}

#[derive(Template)]
#[template(path = "prompt/fusion_lead.md", escape = "none")]
struct FusionLeadTemplate<'a> {
    sidekick_model: &'a str,
}

#[derive(Template)]
#[template(path = "prompt/fusion_sidekick.md", escape = "none")]
struct FusionSidekickTemplate;

/// Renders `<fusion_mode>` for a Fusion lead session; `None` for non-Fusion modes.
#[must_use]
pub fn build_fusion_lead_context(execution_mode: &ExecutionMode) -> Option<String> {
    match execution_mode {
        ExecutionMode::Fusion { sidekick_model } => Some(
            FusionLeadTemplate {
                sidekick_model: &sidekick_model.to_string(),
            }
            .render()
            .unwrap_or_else(|error| panic!("failed to render fusion lead mode: {error}")),
        ),
        ExecutionMode::Standard | ExecutionMode::Orchestrator => None,
    }
}

/// Renders `<fusion_mode>` for a persistent Fusion companion sidekick session.
#[must_use]
pub fn build_fusion_sidekick_context() -> String {
    FusionSidekickTemplate
        .render()
        .unwrap_or_else(|error| panic!("failed to render fusion sidekick mode: {error}"))
}

#[derive(Template)]
#[template(path = "prompt/workdirs.md", escape = "none")]
struct WorkspaceWorkdirsTemplate {
    workdirs: Vec<WorkspaceDirEntry>,
}

struct WorkspaceDirEntry {
    path: String,
    description: String,
}

impl From<&MayWorkspaceDir> for WorkspaceDirEntry {
    fn from(value: &MayWorkspaceDir) -> Self {
        Self {
            path: value.path.display().to_string(),
            description: value
                .description
                .clone()
                .unwrap_or_else(|| "User-approved directory".to_string()),
        }
    }
}

/// The approved workspace directories as an external block; `None` while
/// none is approved.
pub fn build_workspace_workdirs_context(workspace: &MayWorkspace) -> Option<ExternalContent> {
    // Only writable approvals belong in context: a read-only grant is no
    // approved write root, and saying it were one invites writes it rejects.
    let workdirs: Vec<WorkspaceDirEntry> = workspace
        .config
        .workdirs
        .iter()
        .filter(|dir| dir.permission == crate::workspace::Permission::ReadWrite)
        .map(WorkspaceDirEntry::from)
        .collect();
    if workdirs.is_empty() {
        return None;
    }
    let content = WorkspaceWorkdirsTemplate { workdirs }
        .render()
        .unwrap_or_else(|error| panic!("failed to render workspace workdirs: {error}"));
    Some(ExternalContent::data(WORKDIRS_SOURCE, content))
}

/// The profile's extracted memories as an external block; `None` when there
/// are none.
pub fn build_profile_memories(
    memories: &crate::memory::ProfileMemories,
) -> Option<ExternalContent> {
    (!memories.is_empty())
        .then(|| ExternalContent::data(PROFILE_MEMORIES_SOURCE, memories.to_context_string()))
}

/// One session repository clone shown in runtime context.
#[derive(Clone)]
pub struct RepoCloneEntry {
    /// Clone path inside the session sandbox.
    pub clone_path: PathBuf,
    /// Checkout or remote the clone came from.
    pub source: String,
}

#[derive(Template)]
#[template(path = "prompt/repo_clones.md", escape = "none")]
struct RepoClonesTemplate {
    clones: Vec<RepoCloneTemplateEntry>,
    non_interactive: bool,
}

struct RepoCloneTemplateEntry {
    path: String,
    source: String,
}

/// Builds the optional `repo_clones` block listing this session's private
/// repository clones.
///
/// # Panics
/// Panics when a clone lies outside the session directory: a container
/// session cannot see it, so the caller broke the clone-placement invariant.
pub fn build_repo_clones_context(
    clones: &[RepoCloneEntry],
    environment: &AgentEnvironment,
    session_paths: &SessionPaths,
    non_interactive: bool,
) -> Option<String> {
    if clones.is_empty() {
        return None;
    }
    let template = RepoClonesTemplate {
        clones: clones
            .iter()
            .map(|c| RepoCloneTemplateEntry {
                path: sandbox_visible_path(environment, session_paths, &c.clone_path),
                source: c.source.clone(),
            })
            .collect(),
        non_interactive,
    };
    Some(
        template
            .render()
            .unwrap_or_else(|error| panic!("failed to render repo clones context: {error}")),
    )
}

/// A path under the session directory as the shell sees it: the host path
/// natively, or the same location under the container workspace mount.
///
/// # Panics
/// Panics in a container session when `host_path` is outside the session
/// directory, which the container does not mount.
fn sandbox_visible_path(
    environment: &AgentEnvironment,
    session_paths: &SessionPaths,
    host_path: &Path,
) -> String {
    match environment {
        AgentEnvironment::Local => host_path.display().to_string(),
        AgentEnvironment::Container { .. } => {
            let relative = host_path
                .strip_prefix(session_paths.root())
                .unwrap_or_else(|_| {
                    panic!(
                        "{} is outside the session directory {} that the container mounts",
                        host_path.display(),
                        session_paths.root().display()
                    )
                });
            Path::new(crate::container::lifecycle::CONTAINER_WORKSPACE)
                .join(relative)
                .display()
                .to_string()
        }
    }
}

fn host_operating_system_label() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macOS",
        "linux" => "Linux",
        "windows" => "Windows",
        other => other,
    }
}

#[cfg(test)]
#[path = "runtime_context_tests.rs"]
mod tests;
