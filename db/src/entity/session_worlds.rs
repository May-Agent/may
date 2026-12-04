//! Persisted World Creator Mode row model for sessions.

/// Persisted World Creator Mode configuration of a session.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, skyzen::FromRow)]
pub struct Model {
    /// Owning session id.
    pub session_id: String,
    /// World premise prompt passed via `/world <prompt>`.
    pub prompt: String,
    /// Model selector (`provider::model`) driving the hidden World Agent.
    pub model: String,
    /// Last update timestamp (ISO 8601).
    pub updated_at: String,
}
