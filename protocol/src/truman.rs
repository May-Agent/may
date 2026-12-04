//! Experimental Truman mode types shared across protocol, DB, agent, daemon, and UI.

use crate::model_selector::ModelSelector;

/// Companion role string stored in `session_companions.role` for Truman simulators.
pub const TRUMAN_ROLE: &str = "truman";

/// Persisted Truman mode configuration for a session.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TrumanModeState {
    /// World premise prompt provided via `/truman <prompt>`.
    pub prompt: String,
    /// Model selector (`provider::model`) driving the hidden Truman simulator agent.
    #[schema(value_type = String)]
    pub model: ModelSelector,
}
