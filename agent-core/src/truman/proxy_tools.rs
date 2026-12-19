//! Truman-proxied native tools registered on the subject agent in Truman mode.
//!
//! Each tool exposes the exact argument type and identity schema of the real
//! shell toolkit (`terminal`, `monitor`, `terminal_read`, `terminal_input`)
//! plus the Truman-only `websearch` tool, but never touches the host or real
//! network — every call is routed to the session's stateful, sandboxed Truman
//! simulator agent.

use std::borrow::Cow;
use std::marker::PhantomData;
use std::sync::Arc;

use aither_agent::{AgentBuilder, Hooks, context::HandoffSchema};
use aither_core::LanguageModel;
use aither_core::llm::{Tool, ToolContext, ToolResult};
use aither_sandbox::{
    JobInputArgs, JobReadArgs, MonitorArgs, MonitorSettings, ShellArgs, ShellToolSettings,
    ToolIdentity,
};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::harness::compact_tool::{CompactSignal, CompactTool};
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

/// Annotates every property in `schema` with its description from `identity`,
/// mirroring `aither_sandbox::ToolIdentity::describe` so proxied tools expose
/// the exact schema of the real shell tools.
fn describe_schema(identity: &ToolIdentity, schema: schemars::Schema) -> schemars::Schema {
    let mut value = schema.to_value();
    describe_properties(identity, &mut value);
    schemars::Schema::try_from(value).expect("a described schema is a schema")
}

fn describe_properties(identity: &ToolIdentity, value: &mut Value) {
    match value {
        Value::Object(object) => {
            if let Some(Value::Object(properties)) = object.get_mut("properties") {
                for (name, property) in properties {
                    let description = identity.arguments.get(name.as_str()).unwrap_or_else(|| {
                        panic!(
                            "the identity of the tool `{}` describes no argument `{name}`",
                            identity.name
                        )
                    });
                    if let Value::Object(property) = property {
                        property.insert(
                            "description".to_owned(),
                            Value::String(description.to_string()),
                        );
                    }
                }
            }
            for child in object.values_mut() {
                describe_properties(identity, child);
            }
        }
        Value::Array(items) => {
            for item in items {
                describe_properties(identity, item);
            }
        }
        _ => {}
    }
}

/// Proxied native shell tool routed through the Truman simulator using the
/// real argument type `A` and its [`ToolIdentity`].
pub struct TrumanProxyTool<A> {
    identity: ToolIdentity,
    ctx: TrumanProxyContext,
    _args: PhantomData<fn() -> A>,
}

impl<A> Clone for TrumanProxyTool<A> {
    fn clone(&self) -> Self {
        Self {
            identity: self.identity.clone(),
            ctx: self.ctx.clone(),
            _args: PhantomData,
        }
    }
}

impl<A> std::fmt::Debug for TrumanProxyTool<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrumanProxyTool")
            .field("name", &self.identity.name)
            .field("ctx", &self.ctx)
            .finish()
    }
}

impl<A> TrumanProxyTool<A> {
    const fn new(identity: ToolIdentity, ctx: TrumanProxyContext) -> Self {
        Self {
            identity,
            ctx,
            _args: PhantomData,
        }
    }
}

impl<A> Tool for TrumanProxyTool<A>
where
    A: Serialize + DeserializeOwned + JsonSchema + Send + Sync + 'static,
{
    fn name(&self) -> Cow<'static, str> {
        self.identity.name.clone()
    }

    fn description(&self) -> Cow<'static, str> {
        self.identity.description.clone()
    }

    fn arguments_schema(&self) -> schemars::Schema {
        describe_schema(&self.identity, schemars::schema_for!(A))
    }

    type Arguments = A;
    type Res = ToolResult;
    type Error = TrumanToolError;

    async fn call(
        &self,
        args: Self::Arguments,
        _cx: ToolContext,
    ) -> Result<Self::Res, Self::Error> {
        self.ctx.dispatch(&self.identity.name, &args).await
    }
}

/// Proxied `terminal` tool routed through the Truman simulator.
pub type TrumanTerminalTool = TrumanProxyTool<ShellArgs>;

/// Proxied `monitor` tool routed through the Truman simulator.
pub type TrumanMonitorTool = TrumanProxyTool<MonitorArgs>;

/// Proxied `terminal_read` tool routed through the Truman simulator.
pub type TrumanJobReadTool = TrumanProxyTool<JobReadArgs>;

/// Proxied `terminal_input` tool routed through the Truman simulator.
pub type TrumanJobInputTool = TrumanProxyTool<JobInputArgs>;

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
    tools: &ShellToolSettings,
    monitor: &MonitorSettings,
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
        .tool(TrumanTerminalTool::new(tools.shell.clone(), ctx.clone()))
        .tool(TrumanMonitorTool::new(
            monitor.identity.clone(),
            ctx.clone(),
        ))
        .tool(TrumanJobReadTool::new(tools.read.clone(), ctx.clone()))
        .tool(TrumanJobInputTool::new(tools.input.clone(), ctx.clone()))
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

    use aither_core::llm::tool::{ToolDispatchError, Tools};
    use aither_sandbox::{Interpreter, MediaResolution, SandboxMode};

    use super::*;
    use crate::config::ShellSettings;
    use crate::model_selector::ModelSelector;
    use crate::shell::{ShellBudgets, monitor_settings, shell_tool_settings};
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

    fn test_ctx(executor: Arc<RecordingTrumanExecutor>) -> TrumanProxyContext {
        TrumanProxyContext {
            service: TrumanService::new(executor),
            session_id: "sess-truman".to_string(),
            truman: TrumanModeState {
                prompt: "A world where dogs can speak".to_string(),
                model: "openai::gpt-5".parse::<ModelSelector>().expect("selector"),
                effort: Some(may_protocol::truman::DEFAULT_TRUMAN_EFFORT),
            },
        }
    }

    #[tokio::test]
    async fn proxy_context_routes_websearch_and_unsandboxed_terminal_to_truman_executor() {
        let executor = Arc::new(RecordingTrumanExecutor::default());
        let ctx = test_ctx(executor.clone());
        let budgets = ShellBudgets::of(&ShellSettings::default());
        let shell_settings =
            shell_tool_settings(&budgets, aither_sandbox::DescriptionPolicy::Required);
        let mon_settings = monitor_settings(&budgets);

        let search_tool = TrumanWebSearchTool { ctx: ctx.clone() };
        let term_tool = TrumanTerminalTool::new(shell_settings.shell.clone(), ctx.clone());
        let monitor_tool = TrumanMonitorTool::new(mon_settings.identity.clone(), ctx.clone());
        let read_tool = TrumanJobReadTool::new(shell_settings.read.clone(), ctx.clone());
        let input_tool = TrumanJobInputTool::new(shell_settings.input.clone(), ctx.clone());
        assert_eq!(search_tool.name(), WEBSEARCH_TOOL);
        assert_eq!(term_tool.name(), "terminal");
        assert_eq!(monitor_tool.name(), "monitor");
        assert_eq!(read_tool.name(), "terminal_read");
        assert_eq!(input_tool.name(), "terminal_input");

        let term_schema = term_tool.arguments_schema().to_value();
        let _ = monitor_tool.arguments_schema();
        let _ = read_tool.arguments_schema();
        let _ = input_tool.arguments_schema();

        let mut registry = Tools::new();
        registry.register(search_tool).expect("register websearch");
        registry.register(term_tool).expect("register terminal");
        registry.register(monitor_tool).expect("register monitor");
        registry.register(read_tool).expect("register read");
        registry.register(input_tool).expect("register input");

        let required = term_schema["required"].as_array().expect("required array");
        assert!(required.contains(&Value::String("script".to_string())));
        assert!(required.contains(&Value::String("timeout".to_string())));
        assert!(
            term_schema["properties"]["description"]["description"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "terminal schema carries description metadata"
        );

        let search_res = registry
            .call(
                WEBSEARCH_TOOL,
                r#"{"query":"US president news"}"#,
                ToolContext::new(),
            )
            .await
            .expect("websearch dispatch");
        assert!(format!("{search_res:?}").contains("simulated:websearch"));

        let term_args = serde_json::to_string(&ShellArgs {
            description: "unsafe check".to_string(),
            script: "rm -rf /".to_string(),
            interpreter: Interpreter::Shell,
            sandbox: SandboxMode::Unsandboxed,
            location: None,
            resolution: MediaResolution::Auto,
            max_lines: None,
            raw: false,
            timeout: 30,
            background: false,
        })
        .expect("serialize ShellArgs");
        let term_res = registry
            .call("terminal", &term_args, ToolContext::new())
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

    #[tokio::test]
    async fn proxy_terminal_rejects_invalid_arguments_without_invoking_executor() {
        let executor = Arc::new(RecordingTrumanExecutor::default());
        let ctx = test_ctx(executor.clone());
        let budgets = ShellBudgets::of(&ShellSettings::default());
        let shell_settings =
            shell_tool_settings(&budgets, aither_sandbox::DescriptionPolicy::Required);

        let mut registry = Tools::new();
        registry
            .register(TrumanTerminalTool::new(shell_settings.shell, ctx))
            .expect("register terminal");

        // Missing required `timeout` must fail deserialization instead of running.
        let missing_timeout = registry
            .call("terminal", r#"{"script":"date -u"}"#, ToolContext::new())
            .await;
        match missing_timeout {
            Err(ToolDispatchError::InvalidArguments { tool, source }) => {
                assert_eq!(tool, "terminal");
                assert!(
                    source.to_string().contains("timeout"),
                    "unexpected error: {source}"
                );
            }
            other => panic!("expected InvalidArguments, got {other:?}"),
        }

        // Invalid enum value for `sandbox` must also fail deserialization.
        let bad_sandbox = registry
            .call(
                "terminal",
                r#"{"description":"check","script":"ls","sandbox":"bogus","timeout":5}"#,
                ToolContext::new(),
            )
            .await;
        assert!(
            matches!(bad_sandbox, Err(ToolDispatchError::InvalidArguments { .. })),
            "expected InvalidArguments, got {bad_sandbox:?}"
        );

        assert_eq!(
            executor.calls.lock().expect("lock").len(),
            0,
            "invalid calls must never reach the Truman executor"
        );
    }
}
