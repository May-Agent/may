//! Daemon runtime for experimental Truman mode's persistent simulator agent.
//!
//! Manages hidden companion sessions linked via `session_companions` with role
//! `truman`, serializes concurrent tool calls from the subject agent per parent
//! session so simulated state stays strictly consistent, and drives turns through
//! the daemon's standard `run_companion_turn` + `ParkedAgents` + `history.db`
//! pipeline.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use may_agent_core::truman::{
    TRUMAN_ROLE, TrumanExecutor, TrumanService, TrumanToolRequest, render_truman_tool_call,
};

use crate::session::{MayHomePaths, SandboxResourceLayout, SessionStore};
use crate::state::DaemonState;

/// Daemon-backed [`TrumanExecutor`] driving persistent hidden Truman simulator sessions.
#[derive(Clone)]
pub struct DaemonTrumanExecutor {
    state: Arc<DaemonState>,
    /// Per-parent-session async locks so parallel tool calls from a single subject
    /// turn run sequentially against the stateful Truman simulator.
    locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl std::fmt::Debug for DaemonTrumanExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonTrumanExecutor")
            .finish_non_exhaustive()
    }
}

impl DaemonTrumanExecutor {
    /// Builds a [`TrumanService`] backed by `state`.
    #[must_use]
    pub fn service(state: Arc<DaemonState>) -> TrumanService {
        let executor = Arc::new(Self {
            state,
            locks: Arc::new(Mutex::new(HashMap::new())),
        });
        TrumanService::new(executor)
    }

    fn session_lock(&self, parent_session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self
            .locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .entry(parent_session_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn ensure_truman_session(
        &self,
        parent_session_id: &str,
        truman: &may_protocol::truman::TrumanModeState,
    ) -> Result<String, String> {
        let db = self.state.db();
        let parent = db
            .get_session(parent_session_id)
            .await
            .map_err(|error| format!("failed to load parent session: {error}"))?
            .ok_or_else(|| format!("parent session '{parent_session_id}' not found"))?;
        let store = SessionStore::new(MayHomePaths::new(self.state.may_dir.clone()));
        let model_str = truman.model.to_string();
        let effort = truman
            .effort
            .or_else(|| self.state.config_snapshot().experimental.truman_effort)
            .unwrap_or(may_protocol::truman::DEFAULT_TRUMAN_EFFORT);
        let effort = may_protocol::model_selector::reasoning_effort_label(effort);

        let existing = db
            .companion_session_for(parent_session_id, TRUMAN_ROLE)
            .await
            .map_err(|error| format!("failed to look up truman companion session: {error}"))?;

        let truman_id = if let Some(id) = existing
            && db
                .session_exists(&id)
                .await
                .map_err(|error| format!("failed to check truman companion session: {error}"))?
        {
            id
        } else {
            let candidate = format!("{parent_session_id}-truman");
            let id =
                if db.session_exists(&candidate).await.map_err(|error| {
                    format!("failed to check candidate truman session id: {error}")
                })? {
                    format!(
                        "{parent_session_id}-truman-{}",
                        jiff::Timestamp::now().as_millisecond()
                    )
                } else {
                    candidate
                };
            let title = format!("Truman ({parent_session_id})");
            db.create_session_in_profile(
                &id,
                Some(&title),
                Some(&model_str),
                parent.profile_id.as_deref(),
            )
            .await
            .map_err(|error| format!("failed to create truman companion session: {error}"))?;
            // Isolate the Truman simulator's working directory to its own sandbox; never bind parent cwd/repo.
            let sandbox_dir = store.sandbox_dir(&id, parent.profile_id.as_deref());
            let _ = db
                .set_session_cwd(&id, &sandbox_dir.display().to_string())
                .await;
            db.link_companion_session(&id, parent_session_id, TRUMAN_ROLE)
                .await
                .map_err(|error| format!("failed to link truman companion session: {error}"))?;
            id
        };

        db.update_session(&truman_id, None, Some(&model_str), Some(Some(effort)))
            .await
            .map_err(|error| {
                format!("failed to update truman companion model and effort: {error}")
            })?;
        store
            .create_session_dirs(
                &truman_id,
                parent.profile_id.as_deref(),
                SandboxResourceLayout::Symlinked,
            )
            .await
            .map_err(|error| format!("failed to prepare truman companion sandbox: {error}"))?;
        Ok(truman_id)
    }

    async fn execute_inner(&self, request: TrumanToolRequest) -> Result<String, String> {
        let lock = self.session_lock(&request.parent_session_id);
        let _turn_lock = lock.lock().await;

        let truman_id = self
            .ensure_truman_session(&request.parent_session_id, &request.truman)
            .await?;

        let guard = self
            .state
            .runtime_service
            .runs()
            .acquire(&truman_id)
            .await
            .map_err(|error| format!("failed to acquire truman simulator run: {error}"))?;

        let prompt = render_truman_tool_call(&request.tool_name, &request.arguments_json);
        super::chat::run_companion_turn(&self.state, &truman_id, prompt, guard).await
    }
}

impl TrumanExecutor for DaemonTrumanExecutor {
    fn execute<'a>(
        &'a self,
        request: TrumanToolRequest,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        Box::pin(async move { self.execute_inner(request).await })
    }
}

#[cfg(test)]
mod tests {
    use super::{DaemonTrumanExecutor, TRUMAN_ROLE};
    use aither_core::llm::model::ReasoningEffort;
    use may_config::config::MayConfig;
    use may_protocol::model_selector::ModelSelector;
    use may_protocol::truman::TrumanModeState;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    async fn test_state(
        effort: Option<ReasoningEffort>,
    ) -> (tempfile::TempDir, Arc<crate::state::DaemonState>) {
        crate::test_support::install_global_executor();
        let dir = tempfile::tempdir().expect("temp dir");
        let mut config = MayConfig::default();
        config.experimental.truman_effort = effort;
        let state = Arc::new(
            crate::state::DaemonState::for_test(dir.path(), config)
                .await
                .expect("daemon state"),
        );
        if state
            .db()
            .get_profile(&state.default_profile_id)
            .await
            .expect("profile lookup")
            .is_none()
        {
            state
                .db()
                .create_profile(crate::db::CreateProfileParams {
                    id: &state.default_profile_id,
                    name: "Test",
                    environment: crate::db::ProfileEnvironmentKind::Local,
                    slug: None,
                    icon: None,
                    persona: None,
                    preferences: None,
                    location_aware: false,
                })
                .await
                .expect("create default profile");
        }
        (dir, state)
    }

    fn truman_state(effort: Option<ReasoningEffort>) -> TrumanModeState {
        TrumanModeState {
            prompt: "A simulated world".to_string(),
            model: ModelSelector::new("openai", "gpt-5"),
            effort,
        }
    }

    #[tokio::test]
    async fn companion_effort_uses_session_then_config_then_low() {
        let (_dir, state) = test_state(Some(ReasoningEffort::High)).await;
        state
            .db()
            .create_session_in_profile(
                "truman-parent",
                Some("Parent"),
                Some("openai::gpt-5"),
                Some(&state.default_profile_id),
            )
            .await
            .expect("create parent");
        let executor = DaemonTrumanExecutor {
            state: state.clone(),
            locks: Arc::new(Mutex::new(HashMap::new())),
        };

        let mut truman = truman_state(Some(ReasoningEffort::Max));
        let companion_id = executor
            .ensure_truman_session("truman-parent", &truman)
            .await
            .expect("create companion");
        let companion = state
            .db()
            .get_session(&companion_id)
            .await
            .expect("read companion")
            .expect("companion exists");
        assert_eq!(companion.reasoning_effort.as_deref(), Some("max"));

        truman.effort = None;
        let again = executor
            .ensure_truman_session("truman-parent", &truman)
            .await
            .expect("update companion");
        assert_eq!(again, companion_id);
        let companion = state
            .db()
            .get_session(&companion_id)
            .await
            .expect("read companion")
            .expect("companion exists");
        assert_eq!(companion.reasoning_effort.as_deref(), Some("high"));

        let _ = state
            .save_and_update_config(|config| {
                config.experimental.truman_effort = None;
            })
            .await
            .expect("clear configured default");
        executor
            .ensure_truman_session("truman-parent", &truman)
            .await
            .expect("update companion to fallback");
        let companion = state
            .db()
            .get_session(&companion_id)
            .await
            .expect("read companion")
            .expect("companion exists");
        assert_eq!(companion.reasoning_effort.as_deref(), Some("low"));

        let linked = state
            .db()
            .companion_session_for("truman-parent", TRUMAN_ROLE)
            .await
            .expect("companion link");
        assert_eq!(linked.as_deref(), Some(companion_id.as_str()));
    }
}
