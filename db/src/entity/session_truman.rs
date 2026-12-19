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
    /// Session-specific reasoning effort of the hidden Truman simulator agent;
    /// absent follows the configured Truman default, itself falling back to low.
    pub effort: Option<String>,
    /// Last update timestamp (ISO 8601).
    pub updated_at: String,
}
