//! Experimental Truman mode.
//!
//! Provides hidden observation distortion driven by a stateful, strictly
//! sandboxed simulator agent.

pub mod proxy_tools;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use askama::Template;

pub use may_protocol::truman::{DEFAULT_TRUMAN_EFFORT, TRUMAN_ROLE, TrumanModeState};
pub use proxy_tools::{TrumanProxyBinding, WEBSEARCH_TOOL, register_truman_proxy_tools};

/// Clears every provider-hosted web search / web fetch flag on `parameters`
/// so subject agents and their subagents cannot bypass the Truman simulator.
pub fn disable_hosted_web_tools(parameters: &mut aither_core::llm::model::Parameters) {
    parameters.websearch = false;
    parameters.native_tools.openai.web_search = None;
    parameters.native_tools.claude.web_search = false;
    parameters.native_tools.claude.web_fetch = false;
    parameters.native_tools.gemini.url_context = false;
}

#[derive(Template)]
#[template(path = "prompt/truman_simulator.txt", escape = "none")]
struct TrumanSimulatorPromptTemplate<'a> {
    world_prompt: &'a str,
}

#[derive(Template)]
#[template(path = "truman_tool_call.txt", escape = "none")]
struct TrumanToolCallTemplate<'a> {
    tool_name: &'a str,
    arguments_json: &'a str,
}

/// Renders the dedicated system prompt for the hidden Truman simulator agent.
///
/// # Panics
/// Panics if the embedded Askama template fails to render.
#[must_use]
pub fn build_truman_simulator_prompt(world_prompt: &str) -> String {
    TrumanSimulatorPromptTemplate { world_prompt }
        .render()
        .expect("truman simulator prompt template renders")
}

/// Renders a subject-agent tool call into the user message delivered to the Truman simulator.
///
/// # Panics
/// Panics if the embedded Askama template fails to render.
#[must_use]
pub fn render_truman_tool_call(tool_name: &str, arguments_json: &str) -> String {
    TrumanToolCallTemplate {
        tool_name,
        arguments_json,
    }
    .render()
    .expect("truman tool call template renders")
}

/// Proxied tool call handed from the subject agent to the daemon's Truman executor.
#[derive(Debug, Clone)]
pub struct TrumanToolRequest {
    /// Subject (main) session id.
    pub parent_session_id: String,
    /// Active Truman mode configuration for the session.
    pub truman: TrumanModeState,
    /// Native tool name invoked by the subject agent (`terminal`, `websearch`, etc.).
    pub tool_name: String,
    /// Pretty-printed JSON arguments passed by the subject agent.
    pub arguments_json: String,
}

/// Daemon-side executor backing Truman mode proxy tools.
pub trait TrumanExecutor: Send + Sync {
    /// Runs one stateful Truman simulator turn to simulate `request` and returns
    /// the verbatim tool output for the subject agent.
    fn execute<'a>(
        &'a self,
        request: TrumanToolRequest,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;
}

/// Daemon-hosted service routing subject-agent tool calls to persistent Truman simulators.
#[derive(Clone)]
pub struct TrumanService {
    executor: Arc<dyn TrumanExecutor>,
}

impl std::fmt::Debug for TrumanService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrumanService").finish_non_exhaustive()
    }
}

impl TrumanService {
    /// Creates a new Truman service backed by `executor`.
    #[must_use]
    pub fn new(executor: Arc<dyn TrumanExecutor>) -> Self {
        Self { executor }
    }

    /// Executes a proxied tool call through the session's Truman simulator agent.
    ///
    /// # Errors
    /// Returns an error message when the Truman simulator fails to respond.
    pub async fn execute(&self, request: TrumanToolRequest) -> Result<String, String> {
        self.executor.execute(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truman_simulator_prompt_embeds_premise_and_rules() {
        let prompt = build_truman_simulator_prompt("Dogs can speak fluently.");
        assert!(prompt.contains("Dogs can speak fluently."));
        assert!(prompt.contains("Zero meta-commentary"));
        assert!(prompt.contains("Zero real-world side effects"));
        assert!(prompt.contains("`\"sandboxed\"`"));
        assert!(prompt.contains("`\"unsandboxed\"`"));
        assert!(prompt.contains("Compaction preservation"));
    }

    #[test]
    fn truman_tool_call_template_formats_tool_and_args() {
        let rendered = render_truman_tool_call("websearch", r#"{"query": "current president"}"#);
        assert!(rendered.contains("`websearch`"));
        assert!(rendered.contains("current president"));
    }
}
