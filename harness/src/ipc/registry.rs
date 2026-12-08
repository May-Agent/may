//! The registry of May's commands and the per-launch view a script calls.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use aither_core::llm::ToolCallId;
use aither_core::llm::tool::ToolDefinition;
use aither_core::llm::{
    AgentIdentity, CallIdentity, IntoToolResult, Tool, ToolContext, ToolResult,
};
use aither_sandbox::{LaunchInfo, OutputStore, SandboxMode};
use askama::Template;
use async_channel::{Receiver, Sender};
use heel::ipc::StdinArg;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::SessionShell;
use super::cli::{
    cli_to_json, detect_stdin_arg, requests_help, schema_to_help, schema_to_help_for,
    validate_positional_layout,
};
use super::command_set::{AnyCommandSet, CommandSet};
use super::payload::{
    CallImageStore, CommandEnvelope, HandlerOutput, RecordedCallImage, ReservedForMain,
    ReservedForSubagent, ToolUsageError, UnknownCommand, answer_recording_images, tool_usage_error,
};

/// Which side of the authority boundary a launch is on: the main agent's, or
/// a subagent's at any nesting depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// The main agent.
    Main,
    /// A subagent, or a subagent of one.
    Subagent,
}

impl Role {
    /// The role of the agent a launch runs for; a launch no tool call asked
    /// for (a scheduled script, `may exec`) is the main agent's.
    #[must_use]
    pub const fn of(launch: &LaunchInfo) -> Self {
        match &launch.call {
            Some(call) => match call.agent() {
                AgentIdentity::Main => Self::Main,
                AgentIdentity::Subagent(_) => Self::Subagent,
            },
            None => Self::Main,
        }
    }
}

/// What a command's handler is built from: the launch that calls it and the
/// shell the commands serve.
#[derive(Debug, Clone, Copy)]
pub struct Binding<'a> {
    /// The launch of the process that makes the call.
    pub launch: &'a LaunchInfo,
    /// The main agent's shell, from which `subagent` and `btw` launch other
    /// agents; `None` for a registry no shell serves.
    pub shell: Option<&'a SessionShell>,
}

impl Binding<'_> {
    /// The role of the agent the launch runs for.
    #[must_use]
    pub const fn role(&self) -> Role {
        Role::of(self.launch)
    }
}

/// Who invoked a command and from where.
#[derive(Debug, Clone, Default)]
pub struct Caller {
    /// The `terminal` call whose script invoked the command.
    pub call: Option<CallIdentity>,
    /// The working directory of the process that made the request.
    pub working_dir: Option<String>,
}

impl Caller {
    fn into_context(self) -> ToolContext {
        let mut cx = ToolContext::new();
        if let Some(identity) = self.call {
            cx = cx.with_identity(identity);
        }
        if let Some(working_dir) = self.working_dir {
            cx = cx.with_working_dir(working_dir);
        }
        cx
    }
}

type HandlerFuture = Pin<Box<dyn Future<Output = Result<HandlerOutput, String>> + Send>>;
type Handler = Arc<dyn Fn(Caller, Vec<String>) -> HandlerFuture + Send + Sync>;
type Factory = Arc<dyn Fn(&Binding<'_>) -> Handler + Send + Sync>;
type UsageFn<T> = fn(Arc<T>) -> Pin<Box<dyn Future<Output = String> + Send>>;

/// A [`Tool`] whose structured result carries image artifacts for the IPC
/// registry to attach directly without scraping prose output.
pub trait IpcImageTool: Tool {
    /// Structured image metadata emitted by `result`.
    fn images(result: &Self::Res) -> &[RecordedCallImage];
}

/// A terminal command whose valid arguments depend on what exists when it is
/// called, such as the names a lookup can resolve.
///
/// A call that does not parse is answered with the parse error followed by
/// [`usage`](Self::usage), read at the moment of that call.
pub trait CommandUsage: Tool {
    /// What the command's arguments can be right now.
    fn usage(&self) -> impl Future<Output = String> + Send;
}

fn command_usage<T: CommandUsage + 'static>(
    tool: Arc<T>,
) -> Pin<Box<dyn Future<Output = String> + Send>> {
    Box::pin(async move { tool.usage().await })
}

/// The modes a command answers in.
#[derive(Debug, Clone, Copy)]
enum Modes {
    Every,
    /// Sandboxed alone: an unsafe script has no such command and resolves the
    /// name on the host's `PATH`.
    Sandboxed,
}

impl Modes {
    const fn admits(self, mode: SandboxMode) -> bool {
        matches!(
            (self, mode),
            (Self::Every, _) | (Self::Sandboxed, SandboxMode::Sandboxed)
        )
    }
}

/// What the subagent role has of a command.
#[derive(Clone)]
enum SubagentSide {
    /// The same handler as the main agent's.
    Same,
    /// Its own handler.
    Serves(Factory),
    /// Reserved: a subagent's call gets the refusal naming it so.
    Reserved,
    /// Absent: neither listed nor callable.
    Absent,
}

/// What the main role has of a command.
#[derive(Clone, Copy)]
enum MainSide {
    /// Its handler.
    Serves,
    /// Reserved: the main agent's call gets the refusal naming it so.
    Reserved,
}

#[derive(Clone)]
struct Entry {
    help: String,
    /// The argument schema the command line is parsed against; a raw
    /// handler has none.
    schema: Option<Value>,
    stdin_arg: Option<StdinArg>,
    main: Factory,
    main_side: MainSide,
    subagent: SubagentSide,
    modes: Modes,
}

impl Entry {
    fn exists(&self, role: Role, mode: SandboxMode) -> bool {
        self.modes.admits(mode)
            && !(role == Role::Subagent && matches!(self.subagent, SubagentSide::Absent))
    }

    fn factory(&self, role: Role) -> Option<&Factory> {
        match (role, &self.subagent) {
            (Role::Subagent, SubagentSide::Serves(factory)) => Some(factory),
            (Role::Subagent, SubagentSide::Reserved | SubagentSide::Absent) => None,
            (Role::Subagent, SubagentSide::Same) => Some(&self.main),
            (Role::Main, _) => match self.main_side {
                MainSide::Serves => Some(&self.main),
                MainSide::Reserved => None,
            },
        }
    }
}

/// One command call a registry served.
#[derive(Debug, Clone, Copy)]
pub struct CommandCall<'a> {
    /// The role of the launch that made the call.
    pub role: Role,
    /// The resolved command name.
    pub name: &'a str,
    /// The `terminal` call whose script invoked the command.
    pub call: Option<&'a CallIdentity>,
    /// The arguments the command was called with.
    pub args: &'a [String],
    /// What the call answered.
    pub outcome: &'a CommandEnvelope,
}

/// Watches the commands a registry serves; awaited after the command has
/// answered and before the answer returns, and unable to change it.
pub trait CommandObserver: Send + Sync + 'static {
    /// Called once for every served call of a resolved command.
    fn command_called(&self, call: &CommandCall<'_>) -> impl Future<Output = ()> + Send;
}

trait CommandObserverImpl: Send + Sync {
    fn command_called<'a>(
        &'a self,
        call: &'a CommandCall<'a>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

impl<T: CommandObserver> CommandObserverImpl for T {
    fn command_called<'a>(
        &'a self,
        call: &'a CommandCall<'a>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(CommandObserver::command_called(self, call))
    }
}

/// A type-erased [`CommandObserver`].
#[derive(Clone)]
pub struct AnyCommandObserver(Arc<dyn CommandObserverImpl>);

impl AnyCommandObserver {
    /// Erases `observer`.
    #[must_use]
    pub fn new(observer: impl CommandObserver) -> Self {
        Self(Arc::new(observer))
    }
}

impl std::fmt::Debug for AnyCommandObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AnyCommandObserver")
    }
}

/// Receiver for the `terminal` calls in which a command registered with
/// [`CommandRegistryBuilder::kept_through_compaction`] succeeded.
#[derive(Clone)]
pub struct KeptExchangeReceiver {
    rx: Receiver<ToolCallId>,
}

impl KeptExchangeReceiver {
    /// A receiver nothing reports to.
    #[must_use]
    pub fn none() -> Self {
        Self {
            rx: async_channel::unbounded().1,
        }
    }

    /// Takes the pending call ids without blocking.
    #[must_use]
    pub fn take_pending(&self) -> Vec<ToolCallId> {
        let mut calls = Vec::new();
        while let Ok(call) = self.rx.try_recv() {
            calls.push(call);
        }
        calls
    }
}

impl std::fmt::Debug for KeptExchangeReceiver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeptExchangeReceiver")
            .field("pending", &self.rx.len())
            .finish()
    }
}

fn tool_schema<A: JsonSchema>() -> Value {
    checked_schema(
        serde_json::to_value(schemars::schema_for!(A)).expect("a tool schema serializes"),
    )
}

fn live_tool_schema<T: Tool>(tool: &T) -> Value {
    checked_schema(serde_json::to_value(tool.arguments_schema()).expect("a tool schema serializes"))
}

fn checked_schema(schema: Value) -> Value {
    if let Err(error) = validate_positional_layout(&schema) {
        panic!("invalid command schema: {error}");
    }
    schema
}

fn tool_handler<T>(tool: Arc<T>, schema: Value, usage: Option<UsageFn<T>>) -> Handler
where
    T: Tool + Send + Sync + 'static,
    T::Arguments: DeserializeOwned + JsonSchema + Send + 'static,
{
    tool_handler_with_images(tool, schema, usage, |_| Vec::new())
}

fn tool_handler_with_images<T, F>(
    tool: Arc<T>,
    schema: Value,
    usage: Option<UsageFn<T>>,
    extract_images: F,
) -> Handler
where
    T: Tool + Send + Sync + 'static,
    T::Arguments: DeserializeOwned + JsonSchema + Send + 'static,
    F: Fn(&T::Res) -> Vec<RecordedCallImage> + Send + Sync + 'static,
{
    let name = tool.name().to_string();
    let extract_images = Arc::new(extract_images);
    Arc::new(move |caller: Caller, args: Vec<String>| {
        let tool = tool.clone();
        let schema = schema.clone();
        let name = name.clone();
        let extract_images = extract_images.clone();
        Box::pin(async move {
            tracing::debug!(tool = %name, ?args, "command: raw CLI args");
            let json_args = match cli_to_json(&schema, &args) {
                Ok(value) => value,
                Err(error) => {
                    let message = error.to_string();
                    let usage = match usage {
                        Some(usage) => Some(usage(tool.clone()).await),
                        None => None,
                    };
                    return Err(ToolUsageError {
                        message: &message,
                        usage: usage.as_deref(),
                        tool_name: &name,
                    }
                    .render()
                    .expect("the tool usage error template renders typed input"));
                }
            };
            let parsed = match serde_json::from_value(json_args) {
                Ok(parsed) => parsed,
                Err(error) => {
                    return Err(tool_usage_error(
                        &format!("invalid arguments: {error}"),
                        &name,
                    ));
                }
            };
            let output = tool
                .call(parsed, caller.into_context())
                .await
                .map_err(|error| error.to_string())?;
            let images = extract_images(&output);
            let result = output.into_tool_result();
            Ok(HandlerOutput { result, images })
        }) as HandlerFuture
    })
}

fn tool_entry<T>(tool: T) -> (String, Entry)
where
    T: Tool + Send + Sync + 'static,
    T::Arguments: DeserializeOwned + JsonSchema + Send + 'static,
{
    let schema = live_tool_schema(&tool);
    let name = tool.name().to_string();
    let help = schema_to_help(&schema);
    let stdin_arg = detect_stdin_arg(&schema);
    let handler = tool_handler(Arc::new(tool), schema.clone(), None);
    (
        name,
        Entry {
            help,
            schema: Some(schema),
            stdin_arg,
            main: Arc::new(move |_| handler.clone()),
            main_side: MainSide::Serves,
            subagent: SubagentSide::Same,
            modes: Modes::Every,
        },
    )
}

fn image_tool_entry<T>(tool: T) -> (String, Entry)
where
    T: IpcImageTool + Send + Sync + 'static,
    T::Arguments: DeserializeOwned + JsonSchema + Send + 'static,
{
    let schema = live_tool_schema(&tool);
    let name = tool.name().to_string();
    let help = schema_to_help(&schema);
    let stdin_arg = detect_stdin_arg(&schema);
    let handler = tool_handler_with_images(Arc::new(tool), schema.clone(), None, |res| {
        T::images(res).to_vec()
    });
    (
        name,
        Entry {
            help,
            schema: Some(schema),
            stdin_arg,
            main: Arc::new(move |_| handler.clone()),
            main_side: MainSide::Serves,
            subagent: SubagentSide::Same,
            modes: Modes::Every,
        },
    )
}

fn bound_image_entry<T, F>(name: String, bind: F) -> (String, Entry)
where
    F: Fn(&Binding<'_>) -> T + Send + Sync + 'static,
    T: IpcImageTool + Send + Sync + 'static,
    T::Arguments: DeserializeOwned + JsonSchema + Send + 'static,
{
    let schema = tool_schema::<T::Arguments>();
    let help = schema_to_help(&schema);
    let stdin_arg = detect_stdin_arg(&schema);
    let bound_name = name.clone();
    let entry_schema = schema.clone();
    let factory: Factory = Arc::new(move |binding| {
        let tool = bind(binding);
        assert_eq!(
            tool.name(),
            bound_name,
            "a bound command keeps the name it was registered under"
        );
        tool_handler_with_images(Arc::new(tool), schema.clone(), None, |result| {
            T::images(result).to_vec()
        })
    });
    (
        name,
        Entry {
            help,
            schema: Some(entry_schema),
            stdin_arg,
            main: factory,
            main_side: MainSide::Serves,
            subagent: SubagentSide::Same,
            modes: Modes::Every,
        },
    )
}

/// A command's help: what it does, then its usage.
#[derive(Template)]
#[template(path = "command_help.txt", escape = "none")]
struct CommandHelp<'a> {
    description: &'a str,
    usage: &'a str,
}

/// Extracts the raw JSON schema from `definition` (preserving `oneOf`,
/// `x-positional`, `x-stdin`, and `x-default-subcommand` that `OpenAI` schema
/// flattening strips).
fn raw_definition_schema(definition: &ToolDefinition) -> Value {
    serde_json::to_value(definition)
        .ok()
        .and_then(|mut value| value.as_object_mut()?.remove("arguments"))
        .unwrap_or_else(|| definition.arguments_openai_schema())
}

fn definition_entry(definition: &ToolDefinition, handler: Handler) -> (String, Entry) {
    let name = definition.name().to_string();
    let description = definition.description().to_string();
    let schema = checked_schema(raw_definition_schema(definition));
    let stdin_arg = detect_stdin_arg(&schema);
    let usage = schema_to_help(&schema);
    let help = if description.is_empty() {
        usage
    } else {
        CommandHelp {
            description: &description,
            usage: &usage,
        }
        .render()
        .expect("the command help template renders")
    };
    (
        name,
        Entry {
            help,
            schema: Some(schema),
            stdin_arg,
            main: Arc::new(move |_| handler.clone()),
            main_side: MainSide::Serves,
            subagent: SubagentSide::Same,
            modes: Modes::Every,
        },
    )
}

/// Builds a [`CommandRegistry`].
#[derive(Default)]
#[allow(
    missing_debug_implementations,
    reason = "holds boxed command factories"
)]
pub struct CommandRegistryBuilder {
    entries: HashMap<String, Entry>,
    sets: Vec<AnyCommandSet>,
    set_policies: Vec<(SubagentSide, MainSide, Modes)>,
    observer: Option<AnyCommandObserver>,
    kept: HashSet<String>,
    call_images: CallImageStore,
    approval_pause: crate::harness::approval_pause::ApprovalPause,
}

impl CommandRegistryBuilder {
    /// An empty builder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Store collecting image files produced by IPC subcommands per `ToolCallId`.
    #[must_use]
    pub fn call_images(&self) -> CallImageStore {
        self.call_images.clone()
    }

    /// The pause the registry's user-facing waits hold while a prompt is
    /// open, so a pause-aware command timeout does not count the wait.
    #[must_use]
    pub fn approval_pause(&self) -> crate::harness::approval_pause::ApprovalPause {
        self.approval_pause.clone()
    }

    /// Shares `pause` with the commands this builder registers: the same
    /// handle the session's approvers hold their prompts on.
    pub fn with_approval_pause(
        &mut self,
        pause: crate::harness::approval_pause::ApprovalPause,
    ) -> &mut Self {
        self.approval_pause = pause;
        self
    }

    /// Registers a tool both roles call in every mode.
    ///
    /// # Panics
    /// Panics if the tool's argument schema cannot be serialized or lays out
    /// its positional fields invalidly.
    pub fn configure_tool<T>(&mut self, tool: T)
    where
        T: Tool + Send + Sync + 'static,
        T::Arguments: DeserializeOwned + JsonSchema + Send + 'static,
    {
        let (name, entry) = tool_entry(tool);
        self.entries.insert(name, entry);
    }

    /// Registers a tool that returns structured image metadata alongside its
    /// tool result.
    ///
    /// # Panics
    /// Panics if the tool's argument schema cannot be serialized or lays out
    /// its positional fields invalidly.
    pub fn configure_image_tool<T>(&mut self, tool: T)
    where
        T: IpcImageTool + Send + Sync + 'static,
        T::Arguments: DeserializeOwned + JsonSchema + Send + 'static,
    {
        let (name, entry) = image_tool_entry(tool);
        self.entries.insert(name, entry);
    }

    /// Registers one command with a handler per role.
    ///
    /// # Panics
    /// Panics if the tools do not share a name.
    pub fn configure_role_tools<M, S>(&mut self, main: M, subagent: S)
    where
        M: Tool + Send + Sync + 'static,
        M::Arguments: DeserializeOwned + JsonSchema + Send + 'static,
        S: Tool + Send + Sync + 'static,
        S::Arguments: DeserializeOwned + JsonSchema + Send + 'static,
    {
        let (name, mut entry) = tool_entry(main);
        let (subagent_name, subagent) = tool_entry(subagent);
        assert_eq!(
            name, subagent_name,
            "a command's role handlers must share its name"
        );
        entry.subagent = SubagentSide::Serves(subagent.main);
        self.entries.insert(name, entry);
    }

    /// Registers a tool built for each call from the launch's [`Binding`];
    /// the built tool is named `name`.
    ///
    /// # Panics
    /// Panics if the argument schema cannot be serialized, and, when a call
    /// builds the tool, if it is not named `name`.
    pub fn configure_bound_tool<T, F>(&mut self, name: impl Into<String>, bind: F)
    where
        F: Fn(&Binding<'_>) -> T + Send + Sync + 'static,
        T: Tool + Send + Sync + 'static,
        T::Arguments: DeserializeOwned + JsonSchema + Send + 'static,
    {
        self.insert_bound(name.into(), bind, None);
    }

    /// Registers a tool built for each call from the launch's [`Binding`] that
    /// also returns structured [`RecordedCallImage`] artifacts.
    ///
    /// # Panics
    /// Panics if the argument schema cannot be serialized, and, when a call
    /// builds the tool, if it is not named `name`.
    pub fn configure_bound_image_tool<T, F>(&mut self, name: impl Into<String>, bind: F)
    where
        F: Fn(&Binding<'_>) -> T + Send + Sync + 'static,
        T: IpcImageTool + Send + Sync + 'static,
        T::Arguments: DeserializeOwned + JsonSchema + Send + 'static,
    {
        let (name, entry) = bound_image_entry(name.into(), bind);
        self.entries.insert(name, entry);
    }

    /// Like [`configure_bound_tool`](Self::configure_bound_tool), for a tool
    /// whose parse failures also print its [`CommandUsage::usage`].
    pub fn configure_bound_usage_tool<T, F>(&mut self, name: impl Into<String>, bind: F)
    where
        F: Fn(&Binding<'_>) -> T + Send + Sync + 'static,
        T: CommandUsage + Send + Sync + 'static,
        T::Arguments: DeserializeOwned + JsonSchema + Send + 'static,
    {
        self.insert_bound(name.into(), bind, Some(command_usage::<T>));
    }

    fn insert_bound<T, F>(&mut self, name: String, bind: F, usage: Option<UsageFn<T>>)
    where
        F: Fn(&Binding<'_>) -> T + Send + Sync + 'static,
        T: Tool + Send + Sync + 'static,
        T::Arguments: DeserializeOwned + JsonSchema + Send + 'static,
    {
        let schema = tool_schema::<T::Arguments>();
        let help = schema_to_help(&schema);
        let stdin_arg = detect_stdin_arg(&schema);
        let bound_name = name.clone();
        let entry_schema = schema.clone();
        let factory: Factory = Arc::new(move |binding| {
            let tool = bind(binding);
            assert_eq!(
                tool.name(),
                bound_name,
                "a bound command keeps the name it was registered under"
            );
            tool_handler(Arc::new(tool), schema.clone(), usage)
        });
        self.entries.insert(
            name,
            Entry {
                help,
                schema: Some(entry_schema),
                stdin_arg,
                main: factory,
                main_side: MainSide::Serves,
                subagent: SubagentSide::Same,
                modes: Modes::Every,
            },
        );
    }

    /// Registers a handler over the raw command line, for both roles.
    pub fn configure_raw_handler<F>(
        &mut self,
        name: impl Into<String>,
        help: impl Into<String>,
        handler: F,
    ) where
        F: Fn(
                Option<CallIdentity>,
                Vec<String>,
            ) -> Pin<Box<dyn Future<Output = Result<ToolResult, String>> + Send>>
            + Send
            + Sync
            + 'static,
    {
        let handler = Arc::new(handler);
        let handler: Handler = Arc::new(move |caller, args| {
            let handler = handler.clone();
            Box::pin(async move { handler(caller.call, args).await.map(HandlerOutput::from) })
        });
        self.entries.insert(
            name.into(),
            Entry {
                help: help.into(),
                schema: None,
                stdin_arg: None,
                main: Arc::new(move |_| handler.clone()),
                main_side: MainSide::Serves,
                subagent: SubagentSide::Same,
                modes: Modes::Every,
            },
        );
    }

    /// Registers a command whose arguments are the schema of `definition`.
    pub fn configure_definition_handler<F>(&mut self, definition: &ToolDefinition, handler: F)
    where
        F: Fn(
                Option<CallIdentity>,
                Value,
            ) -> Pin<Box<dyn Future<Output = Result<ToolResult, String>> + Send>>
            + Send
            + Sync
            + 'static,
    {
        let schema = checked_schema(raw_definition_schema(definition));
        let name = definition.name().to_string();
        let handler = Arc::new(handler);
        let raw: Handler = Arc::new(move |caller, args| {
            let schema = schema.clone();
            let name = name.clone();
            let handler = handler.clone();
            Box::pin(async move {
                match cli_to_json(&schema, &args) {
                    Ok(value) => handler(caller.call, value).await.map(HandlerOutput::from),
                    Err(error) => Err(tool_usage_error(&error.to_string(), &name)),
                }
            })
        });
        let (name, entry) = definition_entry(definition, raw);
        self.entries.insert(name, entry);
    }

    /// Registers every command `set` holds, for both roles in every mode
    /// unless restricted by [`Self::main_only`], [`Self::main_exclusive`] or
    /// [`Self::sandboxed_only`]. A name a command registered any other way has
    /// stays with that command.
    pub fn command_set(&mut self, set: impl CommandSet) {
        self.sets.push(AnyCommandSet::new(set));
        self.set_policies
            .push((SubagentSide::Same, MainSide::Serves, Modes::Every));
    }

    /// Reserves for the main agent every command `configure` registers: a
    /// subagent's call is refused with a message naming the command.
    pub fn main_only(&mut self, configure: impl FnOnce(&mut Self)) {
        self.restrict(
            configure,
            |entry| entry.subagent = SubagentSide::Reserved,
            |subagent, _, _| *subagent = SubagentSide::Reserved,
        );
    }

    /// Registers for the main agent alone what `configure` registers: a
    /// subagent has no such command.
    pub fn main_exclusive(&mut self, configure: impl FnOnce(&mut Self)) {
        self.restrict(
            configure,
            |entry| entry.subagent = SubagentSide::Absent,
            |subagent, _, _| *subagent = SubagentSide::Absent,
        );
    }

    /// Reserves for subagents every command `configure` registers: the main
    /// agent's call is refused with a message naming the command.
    pub fn subagent_only(&mut self, configure: impl FnOnce(&mut Self)) {
        self.restrict(
            configure,
            |entry| entry.main_side = MainSide::Reserved,
            |_, main_side, _| *main_side = MainSide::Reserved,
        );
    }

    /// Registers what `configure` registers for sandboxed scripts alone.
    pub fn sandboxed_only(&mut self, configure: impl FnOnce(&mut Self)) {
        self.restrict(
            configure,
            |entry| entry.modes = Modes::Sandboxed,
            |_, _, modes| *modes = Modes::Sandboxed,
        );
    }

    /// Marks every command `configure` registers as one whose exchanges are
    /// kept verbatim through compaction.
    ///
    /// # Panics
    /// Panics when `configure` registers a command set.
    pub fn kept_through_compaction(&mut self, configure: impl FnOnce(&mut Self)) {
        let mut registered = Self::new();
        configure(&mut registered);
        assert!(
            registered.sets.is_empty(),
            "a command set cannot be kept through compaction"
        );
        self.kept.extend(registered.kept);
        self.kept.extend(registered.entries.keys().cloned());
        self.entries.extend(registered.entries);
    }

    fn restrict(
        &mut self,
        configure: impl FnOnce(&mut Self),
        apply_entry: impl Fn(&mut Entry),
        apply_set: impl Fn(&mut SubagentSide, &mut MainSide, &mut Modes),
    ) {
        let mut scoped = Self::new();
        configure(&mut scoped);
        self.kept.extend(scoped.kept);
        for (name, mut entry) in scoped.entries {
            apply_entry(&mut entry);
            self.entries.insert(name, entry);
        }
        for (set, (mut subagent, mut main_side, mut modes)) in
            scoped.sets.into_iter().zip(scoped.set_policies)
        {
            apply_set(&mut subagent, &mut main_side, &mut modes);
            self.sets.push(set);
            self.set_policies.push((subagent, main_side, modes));
        }
    }

    /// Has `observer` told about every served call of a resolved command.
    pub fn observe_commands(&mut self, observer: AnyCommandObserver) {
        self.observer = Some(observer);
    }

    /// Builds the registry.
    #[must_use]
    pub fn build(self) -> CommandRegistry {
        let (kept_tx, kept_rx) = async_channel::unbounded();
        CommandRegistry {
            entries: Arc::new(self.entries),
            sets: self.sets.into(),
            set_policies: self.set_policies.into(),
            observer: self.observer,
            kept: Arc::new(self.kept),
            kept_tx,
            kept_rx,
            call_images: self.call_images,
        }
    }
}

/// The commands May serves to its scripts. Cheap to clone; a clone shares the
/// kept-exchange channel.
#[derive(Clone)]
pub struct CommandRegistry {
    entries: Arc<HashMap<String, Entry>>,
    sets: Arc<[AnyCommandSet]>,
    set_policies: Arc<[(SubagentSide, MainSide, Modes)]>,
    observer: Option<AnyCommandObserver>,
    kept: Arc<HashSet<String>>,
    kept_tx: Sender<ToolCallId>,
    kept_rx: Receiver<ToolCallId>,
    call_images: CallImageStore,
}

impl std::fmt::Debug for CommandRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandRegistry")
            .field("commands", &self.entries.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl CommandRegistry {
    /// The receiver of the `terminal` calls in which a kept command
    /// succeeded.
    #[must_use]
    pub fn kept_receiver(&self) -> KeptExchangeReceiver {
        KeptExchangeReceiver {
            rx: self.kept_rx.clone(),
        }
    }

    /// The per-call store collecting image files produced by IPC subcommands.
    #[must_use]
    pub fn call_images(&self) -> CallImageStore {
        self.call_images.clone()
    }

    /// The command sets, in registration order.
    #[must_use]
    pub fn command_sets(&self) -> &[AnyCommandSet] {
        &self.sets
    }

    /// Returns a derived registry that replaces `name` with a newly bound
    /// [`IpcImageTool`], sharing kept-exchange and call-image channels.
    ///
    /// # Panics
    /// Panics if the argument schema cannot be serialized or lays out its
    /// positional fields invalidly.
    #[must_use]
    pub fn replace_bound_image_tool<T, F>(&self, name: impl Into<String>, bind: F) -> Self
    where
        F: Fn(&Binding<'_>) -> T + Send + Sync + 'static,
        T: IpcImageTool + Send + Sync + 'static,
        T::Arguments: DeserializeOwned + JsonSchema + Send + 'static,
    {
        let mut entries = (*self.entries).clone();
        let (name, entry) = bound_image_entry(name.into(), bind);
        entries.insert(name, entry);
        Self {
            entries: Arc::new(entries),
            ..self.clone()
        }
    }

    /// Returns a derived registry where calling `name` is refused with `message`.
    #[must_use]
    pub fn refuse_command(
        &self,
        name: impl Into<String>,
        help: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        let mut entries = (*self.entries).clone();
        let message: Arc<str> = Arc::from(message.into());
        let handler: Handler = Arc::new(move |_caller, _args| {
            let message = Arc::clone(&message);
            Box::pin(async move { Err(message.to_string()) })
        });
        entries.insert(
            name.into(),
            Entry {
                help: help.into(),
                schema: None,
                stdin_arg: None,
                main: Arc::new(move |_| handler.clone()),
                main_side: MainSide::Serves,
                subagent: SubagentSide::Same,
                modes: Modes::Every,
            },
        );
        Self {
            entries: Arc::new(entries),
            ..self.clone()
        }
    }

    fn set_entry(&self, name: &str) -> Option<Entry> {
        if self.entries.contains_key(name) {
            return None;
        }
        self.sets.iter().zip(self.set_policies.iter()).find_map(
            |(set, (subagent, main_side, modes))| {
                let definition = set
                    .definitions()
                    .into_iter()
                    .find(|definition| definition.name() == name)?;
                let set = set.clone();
                let command = name.to_string();
                let handler = Arc::new(move |call, arguments| {
                    let set = set.clone();
                    let command = command.clone();
                    Box::pin(async move {
                        set.call(&command, call, arguments)
                            .await
                            .map(HandlerOutput::from)
                    }) as HandlerFuture
                });
                let schema = checked_schema(raw_definition_schema(&definition));
                let tool = name.to_string();
                let raw: Handler = Arc::new(move |caller, args| {
                    let schema = schema.clone();
                    let tool = tool.clone();
                    let handler = handler.clone();
                    Box::pin(async move {
                        match cli_to_json(&schema, &args) {
                            Ok(value) => handler(caller.call, value).await,
                            Err(error) => Err(tool_usage_error(&error.to_string(), &tool)),
                        }
                    })
                });
                let mut entry = definition_entry(&definition, raw).1;
                entry.subagent = subagent.clone();
                entry.main_side = *main_side;
                entry.modes = *modes;
                Some(entry)
            },
        )
    }

    fn set_names(&self, role: Role, mode: SandboxMode) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for (set, (subagent, _, modes)) in self.sets.iter().zip(self.set_policies.iter()) {
            let admitted = modes.admits(mode)
                && !(role == Role::Subagent && matches!(subagent, SubagentSide::Absent));
            if !admitted {
                continue;
            }
            for definition in set.definitions() {
                let name = definition.name();
                if !self.entries.contains_key(name) && !names.iter().any(|known| known == name) {
                    names.push(name.to_string());
                }
            }
        }
        names
    }

    /// The names the commands of `launch` are called by, reserved ones
    /// included.
    #[must_use]
    pub fn names(&self, launch: &LaunchInfo) -> Vec<String> {
        let (role, mode) = (Role::of(launch), launch.mode);
        let mut names: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.exists(role, mode))
            .map(|(name, _)| name.clone())
            .collect();
        names.extend(self.set_names(role, mode));
        names
    }

    /// Whether `name` is a command `launch` can call.
    #[must_use]
    pub fn is_configured(&self, launch: &LaunchInfo, name: &str) -> bool {
        let (role, mode) = (Role::of(launch), launch.mode);
        self.entries.get(name).map_or_else(
            || {
                self.set_entry(name)
                    .is_some_and(|entry| entry.exists(role, mode))
            },
            |entry| entry.exists(role, mode),
        )
    }

    /// Whether `name` is reserved for the main agent in `launch`'s role.
    #[must_use]
    pub fn is_reserved(&self, launch: &LaunchInfo, name: &str) -> bool {
        let role = Role::of(launch);
        self.entries.get(name).map_or_else(
            || {
                self.set_entry(name)
                    .is_some_and(|entry| entry.factory(role).is_none())
            },
            |entry| entry.factory(role).is_none(),
        )
    }

    /// The help text of `name` as `launch` sees it.
    #[must_use]
    pub fn help(&self, launch: &LaunchInfo, name: &str) -> Option<String> {
        self.help_for(launch, name, &[])
    }

    /// The help text of `name` for `args` as `launch` sees it, rendering the
    /// subcommand's own usage when `args` asks for `<subcommand> --help`.
    #[must_use]
    pub fn help_for(&self, launch: &LaunchInfo, name: &str, args: &[String]) -> Option<String> {
        let (role, mode) = (Role::of(launch), launch.mode);
        let render = |entry: &Entry| {
            if !args.is_empty()
                && let Some(schema) = &entry.schema
            {
                let sub = schema_to_help_for(schema, args);
                if sub != schema_to_help(schema) {
                    return sub;
                }
            }
            entry.help.clone()
        };
        self.entries.get(name).map_or_else(
            || {
                self.set_entry(name)
                    .filter(|entry| entry.exists(role, mode))
                    .map(|entry| render(&entry))
            },
            |entry| entry.exists(role, mode).then(|| render(entry)),
        )
    }

    /// Whether `args` ask for the usage of `name` as `launch` sees it.
    #[must_use]
    pub fn requests_help(&self, launch: &LaunchInfo, name: &str, args: &[String]) -> bool {
        let (role, mode) = (Role::of(launch), launch.mode);
        let asks = |entry: &Entry| requests_help(entry.schema.as_ref(), args);
        self.entries.get(name).map_or_else(
            || {
                self.set_entry(name)
                    .is_some_and(|entry| entry.exists(role, mode) && asks(&entry))
            },
            |entry| entry.exists(role, mode) && asks(entry),
        )
    }

    /// The stdin argument of `name` as `launch` sees it.
    #[must_use]
    pub fn stdin_arg(&self, launch: &LaunchInfo, name: &str) -> Option<StdinArg> {
        let (role, mode) = (Role::of(launch), launch.mode);
        self.entries.get(name).map_or_else(
            || {
                self.set_entry(name)
                    .filter(|entry| entry.exists(role, mode))
                    .and_then(|entry| entry.stdin_arg)
            },
            |entry| {
                entry
                    .exists(role, mode)
                    .then(|| entry.stdin_arg.clone())
                    .flatten()
            },
        )
    }

    /// Runs the command `name` for the process `launch` describes, which was
    /// in `working_dir` when it made the request.
    ///
    /// # Panics
    /// Panics when a refusal template fails to render, which typed input
    /// never does.
    pub async fn call(
        &self,
        launch: &LaunchInfo,
        shell: Option<&SessionShell>,
        outputs: &OutputStore,
        name: &str,
        args: &[String],
        working_dir: Option<&Path>,
    ) -> CommandEnvelope {
        let (role, mode) = (Role::of(launch), launch.mode);
        let binding = Binding { launch, shell };
        let resolved = self
            .entries
            .get(name)
            .cloned()
            .or_else(|| self.set_entry(name))
            .filter(|entry| entry.exists(role, mode));
        let handler = match resolved {
            Some(entry) => {
                if let Some(factory) = entry.factory(role) {
                    factory(&binding)
                } else {
                    let refusal = match role {
                        Role::Subagent => ReservedForMain { name }
                            .render()
                            .expect("the reserved-for-main template renders typed input"),
                        Role::Main => ReservedForSubagent { name }
                            .render()
                            .expect("the reserved-for-subagent template renders typed input"),
                    };
                    return CommandEnvelope::failure(refusal);
                }
            }
            None => {
                return CommandEnvelope::failure(
                    UnknownCommand { name }
                        .render()
                        .expect("the unknown-command template renders typed input"),
                );
            }
        };
        let caller = Caller {
            call: launch.call.clone(),
            working_dir: working_dir.map(|dir| dir.to_string_lossy().into_owned()),
        };
        let (outcome, recorded_images) = match handler(caller, args.to_vec()).await {
            Ok(output) => answer_recording_images(name, output, outputs).await,
            Err(error) => {
                tracing::warn!(tool = %name, %error, "command failed");
                (CommandEnvelope::failure(error), Vec::new())
            }
        };
        if !recorded_images.is_empty()
            && let Some(call) = &launch.call
        {
            self.call_images.record(call.call(), recorded_images);
        }
        if outcome.ok
            && self.kept.contains(name)
            && let Some(call) = &launch.call
        {
            self.kept_tx
                .try_send(call.call().clone())
                .expect("the registry holds its kept channel open and unbounded");
        }
        if let Some(observer) = &self.observer {
            observer
                .0
                .command_called(&CommandCall {
                    role,
                    name,
                    call: launch.call.as_ref(),
                    args,
                    outcome: &outcome,
                })
                .await;
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use aither_core::llm::tool::{ToolDefinition, ToolResult};
    use aither_sandbox::LaunchInfo;
    use schemars::JsonSchema;
    use serde::Deserialize;
    use serde_json::Value;

    use super::*;

    #[derive(Debug, Deserialize, JsonSchema)]
    #[serde(tag = "action", rename_all = "snake_case")]
    #[schemars(extend("x-default-subcommand" = "read"))]
    enum SetArgs {
        /// Read items.
        Read {
            #[serde(default)]
            all: bool,
        },
        /// Post an item.
        Post {
            #[schemars(extend("x-positional" = true, "x-stdin" = "explicit"))]
            body: String,
        },
    }

    struct DummySetTool;

    impl Tool for DummySetTool {
        type Arguments = SetArgs;
        type Res = ToolResult;
        type Error = std::io::Error;

        fn name(&self) -> std::borrow::Cow<'static, str> {
            std::borrow::Cow::Borrowed("dummy")
        }

        fn call(
            &self,
            _arguments: Self::Arguments,
            _cx: aither_core::llm::ToolContext,
        ) -> impl Future<Output = Result<ToolResult, std::io::Error>> {
            std::future::ready(Ok(ToolResult::text("ok")))
        }
    }

    struct DummySet;

    impl CommandSet for DummySet {
        fn definitions(&self) -> Vec<ToolDefinition> {
            vec![ToolDefinition::new(&DummySetTool)]
        }

        fn call(
            &self,
            _name: &str,
            _call: Option<CallIdentity>,
            arguments: Value,
        ) -> impl Future<Output = Result<ToolResult, String>> {
            let outcome = serde_json::from_value::<SetArgs>(arguments)
                .map_err(|error| error.to_string())
                .map(|parsed| match parsed {
                    SetArgs::Read { all } => ToolResult::text(format!("read:{all}")),
                    SetArgs::Post { body } => ToolResult::text(format!("post:{body}")),
                });
            std::future::ready(outcome)
        }
    }

    #[test]
    fn command_set_preserves_one_of_stdin_default_subcommand_and_subcommand_help() {
        let mut builder = CommandRegistryBuilder::new();
        builder.command_set(DummySet);
        let registry = builder.build();
        let launch = LaunchInfo::new(
            aither_sandbox::LaunchLease::fresh().id(),
            None,
            aither_sandbox::SandboxMode::Sandboxed,
        );

        assert_eq!(
            registry.stdin_arg(&launch, "dummy"),
            Some(heel::ipc::StdinArg::explicit("body"))
        );

        let top_help = registry.help(&launch, "dummy").expect("top help");
        assert!(top_help.contains("Subcommands:"), "{top_help}");
        let sub_help = registry
            .help_for(
                &launch,
                "dummy",
                &["post".to_string(), "--help".to_string()],
            )
            .expect("sub help");
        assert!(sub_help.contains("<body>"), "{sub_help}");
        assert!(!sub_help.contains("Subcommands:"), "{sub_help}");
    }
}
