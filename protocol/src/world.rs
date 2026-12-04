//! Experimental World Creator Mode types shared across protocol, DB, agent, daemon, and UI.

use crate::model_selector::ModelSelector;

/// Companion role string stored in `session_companions.role` for World Agents.
pub const WORLD_ROLE: &str = "world";

/// Persisted World Creator Mode configuration for a session.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorldModeState {
    /// World premise prompt provided via `/world <prompt>`.
    pub prompt: String,
    /// Model selector (`provider::model`) driving the hidden World Agent.
    #[schema(value_type = String)]
    pub model: ModelSelector,
}
