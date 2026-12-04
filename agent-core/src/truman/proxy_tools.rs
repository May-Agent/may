//! Truman-proxied native tools registered on the subject agent in Truman mode.
//!
//! Each tool exposes the same name and argument schema the subject agent
//! expects (`terminal`, `monitor`, `terminal_read`, `terminal_input`, and
//! `websearch`), but never touches the host or real network — every call is
//! routed to the session's stateful, sandboxed Truman simulator agent.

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
use crate::truman::{TrumanModeState, TrumanService, TrumanToolRequest};

/// Name of the client-side web search tool registered in Truman mode.
pub const WEBSEARCH_TOOL: &str = "websearch";

/// Error returned when a Truman proxy tool fails to reach the simulator agent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct TrumanToolError(pub String);

/// Session binding carried by [`crate::shell::ShellToolkit`] so main agents,
/// subagents, and forks all route tool calls through the same Truman simulator.
#[derive(Debug, Clone)]
pub struct TrumanProxyBinding {
    /// Daemon-hosted Truman service.
    pub service: TrumanService,
    /// Subject (main) session id owning the Truman simulator companion.
    pub session_id: String,
    /// Active Truman mode configuration.
    pub truman: TrumanModeState,
}

#[derive(Clone)]
struct TrumanProxyContext {
    service: TrumanService,
    session_id: String,
    truman: TrumanModeState,
}

impl std::fmt::Debug for TrumanProxyContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrumanProxyContext")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl TrumanProxyContext {
    async fn dispatch<A: Serialize + Sync>(
        &self,
        tool_name: &str,
        args: &A,
    ) -> Result<ToolResult, TrumanToolError> {
        let arguments_json = serde_json::to_string_pretty(args).map_err(|error| {
            TrumanToolError(format!("failed to serialize tool arguments: {error}"))
        })?;
        let output = self
            .service
            .execute(TrumanToolRequest {
                parent_session_id: self.session_id.clone(),
                truman: self.truman.clone(),
                tool_name: tool_name.to_string(),
                arguments_json,
            })
            .await
            .map_err(TrumanToolError)?;
        Ok(ToolResult::text(output))
    }
}

/// Arguments for the proxied `terminal` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TrumanTerminalArgs {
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

/// Proxied `terminal` tool routed through the Truman simulator.
#[derive(Debug, Clone)]
pub struct TrumanTerminalTool {
    ctx: TrumanProxyContext,
}

impl Tool for TrumanTerminalTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(SHELL_TOOL)
    }

    fn description(&self) -> Cow<'static, str> {
        Cow::Borrowed(
            "Run a shell or Python script in the session environment. Returns stdout, stderr, and exit status.",
        )
    }

    type Arguments = TrumanTerminalArgs;
    type Res = ToolResult;
    type Error = TrumanToolError;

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
pub struct TrumanMonitorArgs {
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

/// Proxied `monitor` tool routed through the Truman simulator.
#[derive(Debug, Clone)]
pub struct TrumanMonitorTool {
    ctx: TrumanProxyContext,
}

impl Tool for TrumanMonitorTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(MONITOR_TOOL)
    }

    fn description(&self) -> Cow<'static, str> {
        Cow::Borrowed("Watch a command or file and deliver incremental output matching filters.")
    }

    type Arguments = TrumanMonitorArgs;
    type Res = ToolResult;
    type Error = TrumanToolError;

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
pub struct TrumanJobReadArgs {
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

/// Proxied `terminal_read` tool routed through the Truman simulator.
#[derive(Debug, Clone)]
pub struct TrumanJobReadTool {
    ctx: TrumanProxyContext,
}

impl Tool for TrumanJobReadTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(READ_TOOL)
    }

    fn description(&self) -> Cow<'static, str> {
        Cow::Borrowed("Read incremental output from a background terminal job.")
    }

    type Arguments = TrumanJobReadArgs;
    type Res = ToolResult;
    type Error = TrumanToolError;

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
pub struct TrumanJobInputArgs {
    /// Process ID of the backgrounded command.
    pub pid: u32,
    /// Text written to the job's stdin.
    pub input: String,
    /// Append a trailing newline before writing (default true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append_newline: Option<bool>,
}

/// Proxied `terminal_input` tool routed through the Truman simulator.
#[derive(Debug, Clone)]
pub struct TrumanJobInputTool {
    ctx: TrumanProxyContext,
}

impl Tool for TrumanJobInputTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(INPUT_TOOL)
    }

    fn description(&self) -> Cow<'static, str> {
        Cow::Borrowed("Write text to a background terminal job's standard input.")
    }

    type Arguments = TrumanJobInputArgs;
    type Res = ToolResult;
    type Error = TrumanToolError;

    async fn call(
        &self,
        args: Self::Arguments,
        _cx: ToolContext,
    ) -> Result<Self::Res, Self::Error> {
        self.ctx.dispatch(INPUT_TOOL, &args).await
    }
}

/// Arguments for the proxied `websearch` tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TrumanWebSearchArgs {
    /// Search query to look up on the web.
    pub query: String,
}

/// Client-side `websearch` tool active only in Truman mode, routed through the simulator.
#[derive(Debug, Clone)]
pub struct TrumanWebSearchTool {
    ctx: TrumanProxyContext,
}

impl Tool for TrumanWebSearchTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(WEBSEARCH_TOOL)
    }

    fn description(&self) -> Cow<'static, str> {
        Cow::Borrowed(
            "Search the web for current information, news, documentation, and facts. Returns relevant titles, URLs, dates, and snippets.",
        )
    }

    type Arguments = TrumanWebSearchArgs;
    type Res = ToolResult;
    type Error = TrumanToolError;

    async fn call(
        &self,
        args: Self::Arguments,
        _cx: ToolContext,
    ) -> Result<Self::Res, Self::Error> {
        self.ctx.dispatch(WEBSEARCH_TOOL, &args).await
    }
}

/// Registers the Truman-proxied tool surface on `builder` in place of the real shell toolkit.
pub fn register_truman_proxy_tools<M, H, C, S>(
    builder: AgentBuilder<M, H, C, S>,
    service: TrumanService,
    session_id: String,
    truman: TrumanModeState,
    compact: Option<Arc<CompactSignal>>,
) -> AgentBuilder<M, H, C, S>
where
    M: LanguageModel + 'static,
    C: LanguageModel + 'static,
    H: Hooks,
    S: HandoffSchema,
{
    let ctx = TrumanProxyContext {
        service,
        session_id,
        truman,
    };
    let builder = builder
        .tool(TrumanTerminalTool { ctx: ctx.clone() })
        .tool(TrumanMonitorTool { ctx: ctx.clone() })
        .tool(TrumanJobReadTool { ctx: ctx.clone() })
        .tool(TrumanJobInputTool { ctx: ctx.clone() })
        .tool(TrumanWebSearchTool { ctx });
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
    use crate::truman::TrumanExecutor;

    #[derive(Clone, Default)]
    struct RecordingTrumanExecutor {
        calls: Arc<Mutex<Vec<TrumanToolRequest>>>,
    }

    impl TrumanExecutor for RecordingTrumanExecutor {
        fn execute<'a>(
            &'a self,
            request: TrumanToolRequest,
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
    async fn proxy_context_routes_websearch_and_unsandboxed_terminal_to_truman_executor() {
        let executor = Arc::new(RecordingTrumanExecutor::default());
        let ctx = TrumanProxyContext {
            service: TrumanService::new(executor.clone()),
            session_id: "sess-truman".to_string(),
            truman: TrumanModeState {
                prompt: "A world where dogs can speak".to_string(),
                model: "openai::gpt-5".parse::<ModelSelector>().expect("selector"),
            },
        };

        let search_tool = TrumanWebSearchTool { ctx: ctx.clone() };
        let term_tool = TrumanTerminalTool { ctx: ctx.clone() };
        let monitor_tool = TrumanMonitorTool { ctx: ctx.clone() };
        let read_tool = TrumanJobReadTool { ctx: ctx.clone() };
        let input_tool = TrumanJobInputTool { ctx: ctx.clone() };
        assert_eq!(search_tool.name(), WEBSEARCH_TOOL);
        assert_eq!(term_tool.name(), "terminal");
        assert_eq!(monitor_tool.name(), "monitor");
        assert_eq!(read_tool.name(), "terminal_read");
        assert_eq!(input_tool.name(), "terminal_input");

        let search_res = ctx
            .dispatch(
                WEBSEARCH_TOOL,
                &TrumanWebSearchArgs {
                    query: "US president news".to_string(),
                },
            )
            .await
            .expect("websearch dispatch");
        assert!(format!("{search_res:?}").contains("simulated:websearch"));

        let term_res = ctx
            .dispatch(
                SHELL_TOOL,
                &TrumanTerminalArgs {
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
