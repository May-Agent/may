//! Experimental Truman mode types shared across protocol, DB, agent, daemon, and UI.

use aither_core::llm::model::ReasoningEffort;

use crate::model_selector::ModelSelector;

/// Companion role string stored in `session_companions.role` for Truman simulators.
pub const TRUMAN_ROLE: &str = "truman";

/// Reasoning effort a Truman simulator uses unless the session chooses another rung.
pub const DEFAULT_TRUMAN_EFFORT: ReasoningEffort = ReasoningEffort::Low;

/// Persisted Truman mode configuration for a session.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TrumanModeState {
    /// World premise prompt provided via `/truman <prompt>`.
    pub prompt: String,
    /// Model selector (`provider::model`) driving the hidden Truman simulator agent.
    #[schema(value_type = String)]
    pub model: ModelSelector,
    /// Session-specific reasoning effort of the hidden Truman simulator agent.
    ///
    /// `None` follows the configured Truman default, itself falling back to
    /// [`DEFAULT_TRUMAN_EFFORT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub effort: Option<ReasoningEffort>,
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_TRUMAN_EFFORT, TrumanModeState};

    #[test]
    fn missing_effort_reads_as_no_session_override() {
        let state: TrumanModeState =
            serde_json::from_str(r#"{"prompt":"A simulated world","model":"openai::gpt-5"}"#)
                .expect("legacy truman state");
        assert_eq!(state.effort, None);
        assert_eq!(DEFAULT_TRUMAN_EFFORT, super::ReasoningEffort::Low);
    }
}
