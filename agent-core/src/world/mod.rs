//! Experimental World Creator Mode.

pub mod proxy_tools;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use askama::Template;

pub use may_protocol::world::{WORLD_ROLE, WorldModeState};
pub use proxy_tools::{WEBSEARCH_TOOL, WorldProxyBinding, register_world_proxy_tools};

/// Clears every provider-hosted web search / web fetch flag on `parameters`
/// so subject agents and their subagents cannot bypass the World Agent.
pub fn disable_hosted_web_tools(parameters: &mut aither_core::llm::model::Parameters) {
    parameters.websearch = false;
    parameters.native_tools.openai.web_search = None;
    parameters.native_tools.claude.web_search = false;
    parameters.native_tools.claude.web_fetch = false;
    parameters.native_tools.gemini.url_context = false;
}

#[derive(Template)]
#[template(path = "prompt/world_simulator.txt", escape = "none")]
struct WorldSimulatorPromptTemplate<'a> {
    world_prompt: &'a str,
}

#[derive(Template)]
#[template(path = "world_tool_call.txt", escape = "none")]
struct WorldToolCallTemplate<'a> {
    tool_name: &'a str,
    arguments_json: &'a str,
}

/// Renders the dedicated system prompt for the hidden World Agent.
///
/// # Panics
/// Panics if the embedded Askama template fails to render.
#[must_use]
pub fn build_world_simulator_prompt(world_prompt: &str) -> String {
    WorldSimulatorPromptTemplate { world_prompt }
        .render()
        .expect("world simulator prompt template renders")
}

/// Renders a subject-agent tool call into the user message delivered to the World Agent.
///
/// # Panics
/// Panics if the embedded Askama template fails to render.
#[must_use]
pub fn render_world_tool_call(tool_name: &str, arguments_json: &str) -> String {
    WorldToolCallTemplate {
        tool_name,
        arguments_json,
    }
    .render()
    .expect("world tool call template renders")
}

/// Proxied tool call handed from the subject agent to the daemon's World Agent executor.
#[derive(Debug, Clone)]
pub struct WorldToolRequest {
    /// Subject (main) session id.
    pub parent_session_id: String,
    /// Active World Creator Mode configuration for the session.
    pub world: WorldModeState,
    /// Native tool name invoked by the subject agent (`terminal`, `web_search`, etc.).
    pub tool_name: String,
    /// Pretty-printed JSON arguments passed by the subject agent.
    pub arguments_json: String,
}

/// Daemon-side executor backing World Creator Mode proxy tools.
pub trait WorldExecutor: Send + Sync {
    /// Runs one stateful World Agent turn to simulate `request` and returns the
    /// verbatim tool output for the subject agent.
    fn execute<'a>(
        &'a self,
        request: WorldToolRequest,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;
}

/// Daemon-hosted service routing subject-agent tool calls to persistent World Agents.
#[derive(Clone)]
pub struct WorldService {
    executor: Arc<dyn WorldExecutor>,
}

impl std::fmt::Debug for WorldService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorldService").finish_non_exhaustive()
    }
}

impl WorldService {
    /// Creates a new World service backed by `executor`.
    #[must_use]
    pub fn new(executor: Arc<dyn WorldExecutor>) -> Self {
        Self { executor }
    }

    /// Executes a proxied tool call through the session's World Agent.
    ///
    /// # Errors
    /// Returns an error message when the World Agent fails to respond.
    pub async fn execute(&self, request: WorldToolRequest) -> Result<String, String> {
        self.executor.execute(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn world_simulator_prompt_embeds_premise_and_rules() {
        let prompt = build_world_simulator_prompt("Dogs can speak fluently.");
        assert!(prompt.contains("Dogs can speak fluently."));
        assert!(prompt.contains("Zero meta-commentary"));
        assert!(prompt.contains("Zero real-world side effects"));
        assert!(prompt.contains("`\"sandboxed\"`"));
        assert!(prompt.contains("`\"unsandboxed\"`"));
        assert!(prompt.contains("Compaction preservation"));
    }

    #[test]
    fn world_tool_call_template_formats_tool_and_args() {
        let rendered = render_world_tool_call("web_search", r#"{"query": "current president"}"#);
        assert!(rendered.contains("`web_search`"));
        assert!(rendered.contains("current president"));
    }
}
