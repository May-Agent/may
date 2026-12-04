//! Daemon runtime for experimental World Creator Mode's persistent World Agent.
//!
//! Manages hidden companion sessions linked via `session_companions` with role
//! `world`, serializes concurrent tool calls from the subject agent per parent
//! session so world state stays strictly consistent, and drives turns through
//! the daemon's standard `run_companion_turn` + `ParkedAgents` + `history.db`
//! pipeline.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use may_agent_core::world::{
    WORLD_ROLE, WorldExecutor, WorldService, WorldToolRequest, render_world_tool_call,
};

use crate::model_selector::ModelSelector;
use crate::session::{MayHomePaths, SandboxResourceLayout, SessionStore};
use crate::state::DaemonState;

/// Daemon-backed [`WorldExecutor`] driving persistent hidden World Agent sessions.
#[derive(Clone)]
pub struct DaemonWorldExecutor {
    state: Arc<DaemonState>,
    /// Per-parent-session async locks so parallel tool calls from a single subject
    /// turn run sequentially against the stateful World Agent.
    locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl std::fmt::Debug for DaemonWorldExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonWorldExecutor")
            .finish_non_exhaustive()
    }
}

impl DaemonWorldExecutor {
    /// Builds a [`WorldService`] backed by `state`.
    #[must_use]
    pub fn service(state: Arc<DaemonState>) -> WorldService {
        let executor = Arc::new(Self {
            state,
            locks: Arc::new(Mutex::new(HashMap::new())),
        });
        WorldService::new(executor)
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

    async fn ensure_world_session(
        &self,
        parent_session_id: &str,
        world_model: &ModelSelector,
    ) -> Result<String, String> {
        let db = self.state.db();
        let parent = db
            .get_session(parent_session_id)
            .await
            .map_err(|error| format!("failed to load parent session: {error}"))?
            .ok_or_else(|| format!("parent session '{parent_session_id}' not found"))?;
        let store = SessionStore::new(MayHomePaths::new(self.state.may_dir.clone()));
        let model_str = world_model.to_string();

        let existing = db
            .companion_session_for(parent_session_id, WORLD_ROLE)
            .await
            .map_err(|error| format!("failed to look up world companion session: {error}"))?;

        let world_id = if let Some(id) = existing
            && db
                .session_exists(&id)
                .await
                .map_err(|error| format!("failed to check world companion session: {error}"))?
        {
            db.update_session(&id, None, Some(&model_str), None)
                .await
                .map_err(|error| format!("failed to update world companion model: {error}"))?;
            id
        } else {
            let candidate = format!("{parent_session_id}-world");
            let id =
                if db.session_exists(&candidate).await.map_err(|error| {
                    format!("failed to check candidate world session id: {error}")
                })? {
                    format!(
                        "{parent_session_id}-world-{}",
                        jiff::Timestamp::now().as_millisecond()
                    )
                } else {
                    candidate
                };
            let title = format!("World ({parent_session_id})");
            db.create_session_in_profile(
                &id,
                Some(&title),
                Some(&model_str),
                parent.profile_id.as_deref(),
            )
            .await
            .map_err(|error| format!("failed to create world companion session: {error}"))?;
            // Isolate the World Agent's working directory to its own sandbox; never bind parent cwd/repo.
            let sandbox_dir = store.sandbox_dir(&id, parent.profile_id.as_deref());
            let _ = db
                .set_session_cwd(&id, &sandbox_dir.display().to_string())
                .await;
            db.link_companion_session(&id, parent_session_id, WORLD_ROLE)
                .await
                .map_err(|error| format!("failed to link world companion session: {error}"))?;
            id
        };

        store
            .create_session_dirs(
                &world_id,
                parent.profile_id.as_deref(),
                SandboxResourceLayout::Symlinked,
            )
            .await
            .map_err(|error| format!("failed to prepare world companion sandbox: {error}"))?;
        Ok(world_id)
    }

    async fn execute_inner(&self, request: WorldToolRequest) -> Result<String, String> {
        let lock = self.session_lock(&request.parent_session_id);
        let _turn_lock = lock.lock().await;

        let world_id = self
            .ensure_world_session(&request.parent_session_id, &request.world.model)
            .await?;

        let guard = self
            .state
            .runtime_service
            .runs()
            .acquire(&world_id)
            .await
            .map_err(|error| format!("failed to acquire world agent run: {error}"))?;

        let prompt = render_world_tool_call(&request.tool_name, &request.arguments_json);
        super::chat::run_companion_turn(&self.state, &world_id, prompt, guard).await
    }
}

impl WorldExecutor for DaemonWorldExecutor {
    fn execute<'a>(
        &'a self,
        request: WorldToolRequest,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        Box::pin(async move { self.execute_inner(request).await })
    }
}
