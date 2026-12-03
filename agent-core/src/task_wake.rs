//! The `wake` command a scheduled task's run uses to prompt the session that
//! created the task.
//!
//! The prompt takes the path a message from another agent takes: it is stored
//! in the session's pending-message queue first, so a busy or restarting
//! session does not lose it, and the daemon is then nudged to dispatch what is
//! stored. An idle session starts a turn with it; a busy one receives it after
//! its current turn. Either way the session continues with its own agent.

use std::sync::Arc;

use aither_core::llm::{Tool, ToolContext, ToolResult};
use askama::Template;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::agent_link::{AttributeText, UntrustedText};
use crate::db::ChatDbError;
use crate::session::{
    PendingMessageState, PendingUserMessage, PendingUserMessageMode, SessionRuntimeService,
};
use crate::xml::{XmlBlock, XmlBlockError};

/// Failure of a task's `wake`.
#[derive(Debug, thiserror::Error)]
pub enum TaskWakeError {
    /// The task was created through the API or the web UI.
    #[error(
        "task \"{0}\" was not created by a session, so there is no session to prompt; `wake` only works in tasks an agent created"
    )]
    NoSession(String),
    /// The task was deleted while it ran.
    #[error("task \"{0}\" was deleted, so its prompt is not delivered")]
    Deleted(String),
    /// The runtime serving this run has no session queue.
    #[error("wake is unavailable in this runtime")]
    Unavailable,
    /// The prompt text is empty.
    #[error("the wake prompt is empty")]
    EmptyPrompt,
    /// Storage failed.
    #[error(transparent)]
    Db(#[from] ChatDbError),
    /// The delivery text could not be wrapped as hidden context.
    #[error(transparent)]
    Context(#[from] XmlBlockError),
}

/// The queue of the sessions this daemon hosts, as a task's run reaches it.
#[derive(Clone)]
pub struct SessionPrompts {
    runtime_service: Arc<SessionRuntimeService>,
    /// Receives the id of each session with newly stored work; the daemon
    /// dispatches it.
    wake: async_channel::Sender<String>,
    /// Optional callback waking a resident May Bot when a scheduled task or
    /// webhook targets a bot instead of a session.
    wake_bot: Option<crate::bot::BotWakeFn>,
}

impl std::fmt::Debug for SessionPrompts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionPrompts").finish_non_exhaustive()
    }
}

#[derive(Template)]
#[template(path = "task_prompt.txt", escape = "none")]
struct TaskPromptText<'a> {
    task_id: AttributeText<'a>,
    task_name: AttributeText<'a>,
    body: UntrustedText<'a>,
}

#[derive(Template)]
#[template(path = "task_wake_sent.txt", escape = "none")]
struct TaskWakeSentText<'a> {
    task_name: &'a str,
}

impl SessionPrompts {
    /// Prompts stored in `runtime_service`'s queues; each woken session id is
    /// sent on `wake`.
    #[must_use]
    pub const fn new(
        runtime_service: Arc<SessionRuntimeService>,
        wake: async_channel::Sender<String>,
    ) -> Self {
        Self {
            runtime_service,
            wake,
            wake_bot: None,
        }
    }

    /// Attaches a bot wake callback so `wake` commands and webhook triggers can
    /// wake resident May Bots as well as sessions.
    #[must_use]
    pub fn with_bot_wake(mut self, wake_bot: crate::bot::BotWakeFn) -> Self {
        self.wake_bot = Some(wake_bot);
        self
    }

    /// Queue `body` for `session_id` (or resident bot) as a message from task
    /// `task_id`, behind whatever the target is running, and wake it.
    ///
    /// # Errors
    /// [`TaskWakeError`] on storage failure or unusable text.
    ///
    /// # Panics
    /// When the compile-time message template fails to render.
    pub async fn deliver(
        &self,
        session_id: &str,
        task_id: &str,
        task_name: &str,
        body: &str,
    ) -> Result<(), TaskWakeError> {
        if let Some(bot) = self
            .runtime_service
            .db()
            .find_bot_by_identifier(session_id)
            .await?
        {
            let _ = self
                .runtime_service
                .db()
                .enqueue_bot_inbox(crate::db::NewBotInboxEntry {
                    bot_id: &bot.id,
                    kind: may_protocol::bot::BotInboxKind::TaskWake,
                    sender_id: Some(task_id),
                    sender_name: Some(task_name),
                    body,
                    meta_json: None,
                })
                .await?;
            if let Some(wake_bot) = &self.wake_bot {
                (wake_bot)(&bot.id);
            }
            return Ok(());
        }

        let word = self
            .runtime_service
            .db()
            .get_scheduled_task(task_id)
            .await?
            .ok_or_else(|| TaskWakeError::Deleted(task_name.to_string()))?
            .word
            .expect("a task bound to a session is named by a word of its pool");
        let text = TaskPromptText {
            task_id: AttributeText(&word),
            task_name: AttributeText(task_name),
            body: UntrustedText(body),
        }
        .render()
        .expect("task prompt template must render");
        let message = PendingUserMessage {
            id: None,
            state: PendingMessageState::default(),
            error: None,
            content: String::new(),
            attachments: Vec::new(),
            hidden_context_xml: Some(XmlBlock::parse(text)?),
            created_at: jiff::Timestamp::now().to_string(),
            delivery_mode: PendingUserMessageMode::Queue,
        };
        self.runtime_service
            .enqueue(session_id, message, PendingUserMessageMode::Queue)
            .await?;
        // The receiver lives as long as the daemon; a closed channel means it
        // is shutting down and the stored prompt is dispatched on restart.
        let _ = self.wake.try_send(session_id.to_string());
        Ok(())
    }

    /// Queues `text` for `session_id` as hidden context — a reminder the
    /// session's agent reads as a system message, not a user message — and
    /// wakes the session: an idle one starts a turn with it, a busy one gets
    /// it after its turn.
    ///
    /// # Errors
    /// [`TaskWakeError`] on storage failure or unusable text.
    pub async fn deliver_hidden(
        &self,
        session_id: &str,
        text: String,
    ) -> Result<(), TaskWakeError> {
        let message = PendingUserMessage {
            id: None,
            state: PendingMessageState::default(),
            error: None,
            content: String::new(),
            attachments: Vec::new(),
            hidden_context_xml: Some(XmlBlock::parse(text)?),
            created_at: jiff::Timestamp::now().to_string(),
            delivery_mode: PendingUserMessageMode::Queue,
        };
        self.runtime_service
            .enqueue(session_id, message, PendingUserMessageMode::Queue)
            .await?;
        let _ = self.wake.try_send(session_id.to_string());
        Ok(())
    }

    /// Delivers a webhook payload directly to a resident bot's inbox if
    /// `target_id` matches a bot; returns `Ok(true)` when delivered to a bot.
    ///
    /// # Errors
    /// [`TaskWakeError`] on storage failure.
    pub async fn deliver_webhook_to_bot(
        &self,
        target_id: &str,
        source: &str,
        body: &str,
    ) -> Result<bool, TaskWakeError> {
        let Some(bot) = self
            .runtime_service
            .db()
            .find_bot_by_identifier(target_id)
            .await?
        else {
            return Ok(false);
        };
        let _ = self
            .runtime_service
            .db()
            .enqueue_bot_inbox(crate::db::NewBotInboxEntry {
                bot_id: &bot.id,
                kind: may_protocol::bot::BotInboxKind::WebhookWake,
                sender_id: Some(source),
                sender_name: Some(source),
                body,
                meta_json: None,
            })
            .await?;
        if let Some(wake_bot) = &self.wake_bot {
            (wake_bot)(&bot.id);
        }
        Ok(true)
    }
}

/// Prompt the session that created this task.
///
/// Usage: `wake "<prompt>"` or `wake - < file` / `wake - <<'EOF'` (for
/// example `wake - < "$MAY_TASK_TRIGGER_FILE"`). The prompt reaches the
/// session as a message from the task: it starts a turn when the session is
/// idle and arrives after the current turn when it is busy.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct WakeArgs {
    /// Prompt text to deliver. Pass inline or pass `-` to read from stdin
    /// (`< file`, `<<'EOF'`, or a pipe).
    #[schemars(extend("x-stdin" = "explicit"))]
    pub prompt: String,
}

/// The `wake` command of one task run.
#[derive(Debug, Clone)]
pub struct WakeTool {
    prompts: Option<SessionPrompts>,
    task_id: String,
    task_name: String,
    /// Session that created the task; `None` when it was created through the
    /// API or the web UI.
    session_id: Option<String>,
}

impl WakeTool {
    /// The command for a run of task `task_id`.
    #[must_use]
    pub const fn new(
        prompts: Option<SessionPrompts>,
        task_id: String,
        task_name: String,
        session_id: Option<String>,
    ) -> Self {
        Self {
            prompts,
            task_id,
            task_name,
            session_id,
        }
    }

    async fn wake(&self, prompt: &str) -> Result<(), TaskWakeError> {
        let session_id = self
            .session_id
            .as_deref()
            .ok_or_else(|| TaskWakeError::NoSession(self.task_name.clone()))?;
        let prompts = self.prompts.as_ref().ok_or(TaskWakeError::Unavailable)?;
        let body = prompt.trim();
        if body.is_empty() {
            return Err(TaskWakeError::EmptyPrompt);
        }
        prompts
            .deliver(session_id, &self.task_id, &self.task_name, body)
            .await
    }
}

impl Tool for WakeTool {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("wake")
    }

    type Arguments = WakeArgs;
    type Res = ToolResult;
    type Error = TaskWakeError;

    async fn call(
        &self,
        args: Self::Arguments,
        _cx: ToolContext,
    ) -> Result<Self::Res, Self::Error> {
        self.wake(&args.prompt).await?;
        Ok(ToolResult::text(
            TaskWakeSentText {
                task_name: &self.task_name,
            }
            .render()
            .expect("task wake sent template must render"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{SessionPrompts, TaskWakeError, WakeTool};
    use crate::db::ChatDb;
    use crate::session::{MayHomePaths, SessionRuntimeService};
    use crate::ui_event_bus::UiEventBus;
    use std::sync::Arc;

    #[tokio::test]
    async fn wake_refuses_empty_prompt() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db = ChatDb::open(&temp.path().join("history.db"))
            .await
            .expect("db");
        db.create_session("s1", Some("Main"), None)
            .await
            .expect("session");
        let runtime = Arc::new(SessionRuntimeService::new(
            db,
            UiEventBus::new(),
            MayHomePaths::new(temp.path().join(".may")),
        ));
        let (wake_tx, _wake_rx) = async_channel::unbounded();
        let tool = WakeTool::new(
            Some(SessionPrompts::new(runtime, wake_tx)),
            "t1".to_string(),
            "Check".to_string(),
            Some("s1".to_string()),
        );

        let err = tool.wake("   \n").await.expect_err("empty prompt refused");
        assert!(matches!(err, TaskWakeError::EmptyPrompt));
    }
}
