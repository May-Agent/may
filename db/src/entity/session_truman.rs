//! Persisted Truman mode row model for sessions.

/// Persisted Truman mode configuration of a session.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, skyzen::FromRow)]
pub struct Model {
    /// Owning session id.
    pub session_id: String,
    /// Premise prompt passed via `/truman <prompt>`.
    pub prompt: String,
    /// Model selector (`provider::model`) driving the hidden Truman simulator agent.
    pub model: String,
    /// Last update timestamp (ISO 8601).
    pub updated_at: String,
}
