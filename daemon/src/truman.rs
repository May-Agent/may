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

use crate::model_selector::ModelSelector;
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
        truman_model: &ModelSelector,
    ) -> Result<String, String> {
        let db = self.state.db();
        let parent = db
            .get_session(parent_session_id)
            .await
            .map_err(|error| format!("failed to load parent session: {error}"))?
            .ok_or_else(|| format!("parent session '{parent_session_id}' not found"))?;
        let store = SessionStore::new(MayHomePaths::new(self.state.may_dir.clone()));
        let model_str = truman_model.to_string();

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
            db.update_session(&id, None, Some(&model_str), None)
                .await
                .map_err(|error| format!("failed to update truman companion model: {error}"))?;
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
            .ensure_truman_session(&request.parent_session_id, &request.truman.model)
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
