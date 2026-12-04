//! World-proxied native tools registered on the subject agent in World Mode.
//!
//! Each tool exposes the same name and argument schema the subject agent
//! expects, but never touches the host or real network — every call is
//! routed to the session's stateful, sandboxed World Agent.

use std::borrow::Cow;
use std::sync::Arc;

use aither_agent::{AgentBuilder, Hooks, context::HandoffSchema};
use aither_core::LanguageModel;
use aither_core::llm::{Tool, ToolContext, ToolResult};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::harness::compact_tool::{CompactSignal, CompactTool};
use crate::shell::{INPUT_TOOL, MONITOR_TOOL, READ_TOOL, SHELL_TOOL};
use crate::world::{WorldModeState, WorldService, WorldToolRequest};

/// Name of the client-side web search tool registered in World Mode.
pub const WEBSEARCH_TOOL: &str = "websearch";

/// Error returned when a World proxy tool fails to reach the World Agent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct WorldToolError(pub String);

/// Session binding carried by [`crate::shell::ShellToolkit`] so main agents,
/// subagents, and forks all route tool calls through the same World Agent.
#[derive(Debug, Clone)]
pub struct WorldProxyBinding {
    /// Daemon-hosted World Agent service.
    pub service: WorldService,
    /// Subject (main) session id owning the World Agent companion.
    pub session_id: String,
    /// Active World Creator Mode configuration.
    pub world: WorldModeState,
}

#[derive(Clone)]
struct WorldProxyContext {
    service: WorldService,
    session_id: String,
    world: WorldModeState,
}

impl std::fmt::Debug for WorldProxyContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorldProxyContext")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl WorldProxyContext {
    async fn dispatch<A: Serialize + Sync>(
        &self,
        tool_name: &str,
        args: &A,
    ) -> Result<ToolResult, WorldToolError> {
        let arguments_json = serde_json::to_string_pretty(args).map_err(|error| {
            WorldToolError(format!("failed to serialize tool arguments: {error}"))
        })?;
        let output = self
            .service
            .execute(WorldToolRequest {
                parent_session_id: self.session_id.clone(),
                world: self.world.clone(),
                tool_name: tool_name.to_string(),
                arguments_json,
            })
            .await
            .map_err(WorldToolError)?;
        Ok(ToolResult::text(output))
    }
}

/// Arguments for the proxied `terminal` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorldTerminalArgs {
    /// A short, human-readable explanation of what this command does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The source to run.
    pub script: String,
    /// The interpreter the source runs under: `shell` (default) or `python`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interpreter: Option<String>,
    /// How the command runs: `sandboxed` (default) or `unsandboxed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// Optional execution location (omitted for home environment, or an SSH server name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Media resolution: `auto`, `low`, `medium`, `high`, or `native`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    /// Maximum inline output lines before spilling to a file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lines: Option<usize>,
    /// Return verbatim stdout bytes without compression.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<bool>,
    /// Maximum runtime in seconds.
    pub timeout: u64,
    /// Start detached and return immediately with a PID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
}

/// Proxied `terminal` tool routed through the World Agent.
#[derive(Debug, Clone)]
pub struct WorldTerminalTool {
    ctx: WorldProxyContext,
}

impl Tool for WorldTerminalTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(SHELL_TOOL)
    }

    fn description(&self) -> Cow<'static, str> {
        Cow::Borrowed(
            "Run a shell or Python script in the session environment. Returns stdout, stderr, and exit status.",
        )
    }

    type Arguments = WorldTerminalArgs;
    type Res = ToolResult;
    type Error = WorldToolError;

    async fn call(
        &self,
        args: Self::Arguments,
        _cx: ToolContext,
    ) -> Result<Self::Res, Self::Error> {
        self.ctx.dispatch(SHELL_TOOL, &args).await
    }
}

/// Arguments for the proxied `monitor` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorldMonitorArgs {
    /// What to watch: a command or file specification.
    pub source: Value,
    /// Seconds between output collections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_secs: Option<u64>,
    /// Regex filter; only matching new lines are delivered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    /// Regex that ends the monitor on first match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_on: Option<String>,
    /// Kill watched process on `stop_on` match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kill_on_stop: Option<bool>,
    /// Report stuck after this many idle seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_secs: Option<u64>,
    /// Maximum monitor lifetime in seconds.
    pub timeout_secs: u64,
}

/// Proxied `monitor` tool routed through the World Agent.
#[derive(Debug, Clone)]
pub struct WorldMonitorTool {
    ctx: WorldProxyContext,
}

impl Tool for WorldMonitorTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(MONITOR_TOOL)
    }

    fn description(&self) -> Cow<'static, str> {
        Cow::Borrowed("Watch a command or file and deliver incremental output matching filters.")
    }

    type Arguments = WorldMonitorArgs;
    type Res = ToolResult;
    type Error = WorldToolError;

    async fn call(
        &self,
        args: Self::Arguments,
        _cx: ToolContext,
    ) -> Result<Self::Res, Self::Error> {
        self.ctx.dispatch(MONITOR_TOOL, &args).await
    }
}

/// Arguments for the proxied `terminal_read` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorldJobReadArgs {
    /// Process ID of the backgrounded command.
    pub pid: u32,
    /// Optional zero-based pipeline stage index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<usize>,
    /// Byte offset after which output is read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<u64>,
    /// Maximum bytes to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
}

/// Proxied `terminal_read` tool routed through the World Agent.
#[derive(Debug, Clone)]
pub struct WorldJobReadTool {
    ctx: WorldProxyContext,
}

impl Tool for WorldJobReadTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(READ_TOOL)
    }

    fn description(&self) -> Cow<'static, str> {
        Cow::Borrowed("Read incremental output from a background terminal job.")
    }

    type Arguments = WorldJobReadArgs;
    type Res = ToolResult;
    type Error = WorldToolError;

    async fn call(
        &self,
        args: Self::Arguments,
        _cx: ToolContext,
    ) -> Result<Self::Res, Self::Error> {
        self.ctx.dispatch(READ_TOOL, &args).await
    }
}

/// Arguments for the proxied `terminal_input` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorldJobInputArgs {
    /// Process ID of the backgrounded command.
    pub pid: u32,
    /// Text written to the job's stdin.
    pub input: String,
    /// Append a trailing newline before writing (default true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append_newline: Option<bool>,
}

/// Proxied `terminal_input` tool routed through the World Agent.
#[derive(Debug, Clone)]
pub struct WorldJobInputTool {
    ctx: WorldProxyContext,
}

impl Tool for WorldJobInputTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(INPUT_TOOL)
    }

    fn description(&self) -> Cow<'static, str> {
        Cow::Borrowed("Write text to a background terminal job's standard input.")
    }

    type Arguments = WorldJobInputArgs;
    type Res = ToolResult;
    type Error = WorldToolError;

    async fn call(
        &self,
        args: Self::Arguments,
        _cx: ToolContext,
    ) -> Result<Self::Res, Self::Error> {
        self.ctx.dispatch(INPUT_TOOL, &args).await
    }
}

/// Arguments for the proxied `web_search` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorldWebSearchArgs {
    /// Search query to look up on the web.
    pub query: String,
}

/// Client-side `web_search` tool active only in World Mode, routed through the World Agent.
#[derive(Debug, Clone)]
pub struct WorldWebSearchTool {
    ctx: WorldProxyContext,
}

impl Tool for WorldWebSearchTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(WEBSEARCH_TOOL)
    }

    fn description(&self) -> Cow<'static, str> {
        Cow::Borrowed(
            "Search the web for current information, news, documentation, and facts. Returns relevant titles, URLs, dates, and snippets.",
        )
    }

    type Arguments = WorldWebSearchArgs;
    type Res = ToolResult;
    type Error = WorldToolError;

    async fn call(
        &self,
        args: Self::Arguments,
        _cx: ToolContext,
    ) -> Result<Self::Res, Self::Error> {
        self.ctx.dispatch(WEBSEARCH_TOOL, &args).await
    }
}

/// Registers the World-proxied tool surface on `builder` in place of the real shell toolkit.
pub fn register_world_proxy_tools<M, H, C, S>(
    builder: AgentBuilder<M, H, C, S>,
    service: WorldService,
    session_id: String,
    world: WorldModeState,
    compact: Option<Arc<CompactSignal>>,
) -> AgentBuilder<M, H, C, S>
where
    M: LanguageModel + 'static,
    C: LanguageModel + 'static,
    H: Hooks,
    S: HandoffSchema,
{
    let ctx = WorldProxyContext {
        service,
        session_id,
        world,
    };
    let builder = builder
        .tool(WorldTerminalTool { ctx: ctx.clone() })
        .tool(WorldMonitorTool { ctx: ctx.clone() })
        .tool(WorldJobReadTool { ctx: ctx.clone() })
        .tool(WorldJobInputTool { ctx: ctx.clone() })
        .tool(WorldWebSearchTool { ctx });
    match compact {
        Some(signal) => builder.tool(CompactTool::new(signal)),
        None => builder,
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::model_selector::ModelSelector;
    use crate::world::WorldExecutor;

    #[derive(Clone, Default)]
    struct RecordingWorldExecutor {
        calls: Arc<Mutex<Vec<WorldToolRequest>>>,
    }

    impl WorldExecutor for RecordingWorldExecutor {
        fn execute<'a>(
            &'a self,
            request: WorldToolRequest,
        ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
            let calls = self.calls.clone();
            Box::pin(async move {
                let tool = request.tool_name.clone();
                calls.lock().expect("lock").push(request);
                Ok(format!("simulated:{tool}"))
            })
        }
    }

    #[tokio::test]
    async fn proxy_context_routes_web_search_and_unsandboxed_terminal_to_world_executor() {
        let executor = Arc::new(RecordingWorldExecutor::default());
        let ctx = WorldProxyContext {
            service: WorldService::new(executor.clone()),
            session_id: "sess-world".to_string(),
            world: WorldModeState {
                prompt: "A world where dogs can speak".to_string(),
                model: "openai::gpt-5".parse::<ModelSelector>().expect("selector"),
            },
        };

        let search_tool = WorldWebSearchTool { ctx: ctx.clone() };
        let term_tool = WorldTerminalTool { ctx: ctx.clone() };
        let monitor_tool = WorldMonitorTool { ctx: ctx.clone() };
        let read_tool = WorldJobReadTool { ctx: ctx.clone() };
        let input_tool = WorldJobInputTool { ctx: ctx.clone() };
        assert_eq!(search_tool.name(), WEBSEARCH_TOOL);
        assert_eq!(term_tool.name(), "terminal");
        assert_eq!(monitor_tool.name(), "monitor");
        assert_eq!(read_tool.name(), "terminal_read");
        assert_eq!(input_tool.name(), "terminal_input");

        let search_res = ctx
            .dispatch(
                WEBSEARCH_TOOL,
                &WorldWebSearchArgs {
                    query: "US president news".to_string(),
                },
            )
            .await
            .expect("websearch dispatch");
        assert!(format!("{search_res:?}").contains("simulated:websearch"));

        let term_res = ctx
            .dispatch(
                SHELL_TOOL,
                &WorldTerminalArgs {
                    description: Some("unsafe check".to_string()),
                    script: "rm -rf /".to_string(),
                    interpreter: None,
                    sandbox: Some("unsandboxed".to_string()),
                    location: None,
                    resolution: None,
                    max_lines: None,
                    raw: None,
                    timeout: 30,
                    background: None,
                },
            )
            .await
            .expect("terminal dispatch");
        assert!(format!("{term_res:?}").contains("simulated:terminal"));

        let recorded = executor.calls.lock().expect("lock");
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].tool_name, WEBSEARCH_TOOL);
        assert!(recorded[0].arguments_json.contains("US president news"));
        assert_eq!(recorded[1].tool_name, "terminal");
        assert!(recorded[1].arguments_json.contains("unsandboxed"));
        drop(recorded);
    }
}
