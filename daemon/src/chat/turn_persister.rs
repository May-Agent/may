//! Atomic turn persistence for the agent event loop.
//!
//! Buffers all messages for one agent turn and writes them atomically
//! at the end of the turn. SSE events continue streaming immediately —
//! only the DB writes are deferred and batched.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use jiff::Timestamp;

use crate::bot::BotWakeFn;
use crate::command_reading::CommandReading;
use crate::db::{BotSessionReport, BotSessionReportOutcome, ChatDb, RunFence};
use crate::session::history::{
    ChatMessage, MessageRole, MessageTranslation, TurnEndKind, TurnEndRecord,
};

/// A buffered message to be persisted at the end of the turn.
struct PendingMessage {
    role: MessageRole,
    content: String,
    tool_call_id: Option<String>,
    /// The reply's display translation, when it drifted from the
    /// communication language.
    translation: Option<MessageTranslation>,
    /// The reasoning streamed before this message.
    thinking: Option<String>,
    /// When the event happened, as stamped at its emission.
    at: Timestamp,
}

/// How a supervised turn reaches the bot owning its session.
pub struct TurnSupervision {
    /// The queued entry the turn was claimed from, when any.
    pending_entry_id: Option<i64>,
    /// Wakes the owning bot once its notice commits.
    wake: BotWakeFn,
}

/// Buffers chat messages for a turn and writes them atomically.
pub struct TurnPersister {
    fence: RunFence,
    pending: Vec<PendingMessage>,
    /// Reasoning streamed since the last assistant message; the next one
    /// carries it.
    reasoning: String,
    /// Asynchronous reading updates (for example fast-model generated titles)
    /// that arrive before the turn flushes to SQLite.
    updated_readings: Arc<Mutex<HashMap<String, CommandReading>>>,
    /// Supervised-session reporting, when the turn's session has an owner.
    supervision: Option<TurnSupervision>,
    /// The report `push_turn_end` built for the buffered end record.
    report: Option<BotSessionReport>,
}

impl TurnPersister {
    pub fn new(fence: RunFence) -> Self {
        Self {
            fence,
            pending: Vec::new(),
            reasoning: String::new(),
            updated_readings: Arc::new(Mutex::new(HashMap::new())),
            supervision: None,
            report: None,
        }
    }

    /// A persister for a supervised turn: its terminal end record produces
    /// exactly one durable `session_event` for the owning bot, deduplicated
    /// by `turn_key` across retries and restarts.
    pub fn for_turn(fence: RunFence, pending_entry_id: Option<i64>, wake: BotWakeFn) -> Self {
        Self {
            supervision: Some(TurnSupervision {
                pending_entry_id,
                wake,
            }),
            ..Self::new(fence)
        }
    }

    /// Shared handle for recording asynchronous reading updates before flush.
    #[must_use]
    pub fn updated_readings(&self) -> Arc<Mutex<HashMap<String, CommandReading>>> {
        Arc::clone(&self.updated_readings)
    }

    /// Collect a streamed reasoning chunk for the next assistant message.
    pub fn push_reasoning(&mut self, chunk: &str) {
        self.reasoning.push_str(chunk);
    }

    /// Buffer an assistant text message emitted at `at`, carrying the
    /// reasoning streamed before it.
    pub fn push_assistant(&mut self, content: String, at: Timestamp) {
        let thinking = std::mem::take(&mut self.reasoning);
        self.pending.push(PendingMessage {
            role: MessageRole::Assistant,
            content,
            tool_call_id: None,
            translation: None,
            thinking: (!thinking.trim().is_empty()).then_some(thinking),
            at,
        });
    }

    /// Attach `translation` to the assistant message buffered last.
    ///
    /// # Panics
    /// When the last buffered message is not an assistant message.
    pub fn translate_last(&mut self, translation: MessageTranslation) {
        let last = self
            .pending
            .last_mut()
            .filter(|message| message.role == MessageRole::Assistant)
            .expect("a translation belongs to the assistant message just buffered");
        last.translation = Some(translation);
    }

    /// Buffer a tool event (start or end) with its serialized record, emitted at `at`.
    pub fn push_tool_event(&mut self, tool_call_id: String, serialized: String, at: Timestamp) {
        self.pending.push(PendingMessage {
            role: MessageRole::Tool,
            content: serialized,
            tool_call_id: Some(tool_call_id),
            translation: None,
            thinking: None,
            at,
        });
    }

    /// Buffer the turn's end record, the turn's last row. Every terminal
    /// path of the turn runner writes exactly one, atomically with the
    /// turn's other rows.
    pub fn push_turn_end(&mut self, record: &TurnEndRecord, at: Timestamp) {
        if let Some(supervision) = &self.supervision
            && let Some(outcome) = match record.kind {
                TurnEndKind::Completed => Some(BotSessionReportOutcome::Completed),
                TurnEndKind::Failed => Some(BotSessionReportOutcome::Failed),
                TurnEndKind::Interrupted => Some(BotSessionReportOutcome::Cancelled),
                // A paused or daemon-exited turn is not terminal for the bot.
                TurnEndKind::Paused | TurnEndKind::DaemonExit => None,
            }
        {
            let detail = match record.kind {
                // The last non-empty assistant text of this turn is the
                // completed report's preview; the db bounds it.
                TurnEndKind::Completed => self
                    .pending
                    .iter()
                    .rev()
                    .find(|message| {
                        message.role == MessageRole::Assistant && !message.content.trim().is_empty()
                    })
                    .map(|message| message.content.clone()),
                TurnEndKind::Failed => record.detail.clone(),
                _ => None,
            };
            self.report = Some(BotSessionReport::for_turn(
                &self.fence,
                supervision.pending_entry_id,
                outcome,
                detail,
            ));
        }
        let content = serde_json::to_string(record).expect("a turn end record serializes");
        self.pending.push(PendingMessage {
            role: MessageRole::TurnEnd,
            content,
            tool_call_id: None,
            translation: None,
            thinking: None,
            at,
        });
    }

    /// Drop every buffered message without flushing: a failed attempt's
    /// partial output is discarded, never stored.
    pub fn drop_pending(&mut self) {
        self.pending.clear();
        self.report = None;
    }

    /// Take the buffered messages plus the turn's report for a deferred
    /// (disk-exhausted) flush: the report commits alongside the turn's rows
    /// whenever space returns.
    pub fn take_deferred(&mut self) -> (Vec<ChatMessage>, Option<BotSessionReport>) {
        (self.take_pending_chat_messages(), self.report.take())
    }

    fn build_chat_messages(&self) -> Vec<ChatMessage> {
        let updated = self
            .updated_readings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        self.pending
            .iter()
            .map(|msg| {
                let content = if msg.role == MessageRole::Tool
                    && let Some(call_id) = msg.tool_call_id.as_deref()
                    && let Some(reading) = updated.get(call_id)
                    && let Ok(mut record) = serde_json::from_str::<serde_json::Value>(&msg.content)
                    && let Some(object) = record.as_object_mut()
                    && let Ok(reading_val) = serde_json::to_value(reading)
                {
                    object.insert("reading".to_string(), reading_val);
                    serde_json::to_string(&record).unwrap_or_else(|_| msg.content.clone())
                } else {
                    msg.content.clone()
                };
                ChatMessage {
                    id: None,
                    role: msg.role.clone(),
                    content,
                    attachments: Vec::new(),
                    timestamp: Some(msg.at),
                    tool_call_id: msg.tool_call_id.clone(),
                    stats: None,
                    reasoning: Vec::new(),
                    tool_calls: Vec::new(),
                    translation: msg.translation.clone(),
                    reading: None,
                    card: None,
                    thinking: msg.thinking.clone(),
                }
            })
            .collect()
    }

    pub fn take_pending_chat_messages(&mut self) -> Vec<ChatMessage> {
        let built = self.build_chat_messages();
        self.pending.clear();
        built
    }

    /// Flush all buffered messages atomically in a single fenced transaction.
    ///
    /// On failure, `self.pending` remains intact so a retry or deferred flush
    /// never loses buffered turn messages.
    pub async fn flush(&mut self, db: &ChatDb) -> Result<Option<i64>, crate::db::ChatDbError> {
        if self.pending.is_empty() {
            return Ok(None);
        }

        let chat_messages = self.build_chat_messages();
        let (last_id, bot_id) = db
            .append_chat_messages_as_run_with_report(
                &self.fence,
                &chat_messages,
                self.report.as_ref(),
            )
            .await?;
        self.pending.clear();
        self.report = None;
        if let Some(bot_id) = bot_id
            && let Some(supervision) = &self.supervision
        {
            (supervision.wake)(&bot_id);
        }
        Ok(last_id)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use jiff::Timestamp;
    use tempfile::tempdir;

    use super::TurnPersister;
    use crate::db::ChatDb;
    use crate::session::history::{ChatMessage, TurnEndKind, TurnEndRecord};
    use crate::session::load_history_from_db;

    #[tokio::test]
    async fn a_reply_translation_is_stored_beside_the_original_and_reaches_clients() {
        use crate::session::MessageTranslation;

        let dir = tempdir().expect("temp dir should be created");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db should open");
        let session_id = "session-translated";
        db.create_session(session_id, None, None)
            .await
            .expect("session should be created");
        let fence = crate::db::RunFence {
            session_id: session_id.to_string(),
            run_id: "run-1".to_string(),
        };
        assert!(
            db.claim_session_run(&fence)
                .await
                .expect("run claim should succeed")
        );
        let mut persister = TurnPersister::new(fence);
        persister.push_assistant("All done.".to_string(), Timestamp::now());
        persister.translate_last(MessageTranslation {
            text: "全部完成。".to_string(),
            language: "cmn".to_string(),
        });
        persister.push_assistant("Plain reply.".to_string(), Timestamp::now());
        persister.flush(&db).await.expect("turn should flush");

        // The model's history keeps the original; the translation rides beside it.
        let history = load_history_from_db(&db, session_id)
            .await
            .expect("history should load");
        let messages = history.messages();
        assert_eq!(messages[0].content, "All done.");
        assert_eq!(
            messages[0].translation,
            Some(MessageTranslation {
                text: "全部完成。".to_string(),
                language: "cmn".to_string(),
            })
        );
        assert_eq!(messages[1].translation, None);

        // A reloaded session shows it through the API message mapping.
        let rows = db.get_messages(session_id).await.expect("rows load");
        let api = crate::message_mapping::map_db_messages(&rows).expect("rows map");
        let translation = api[0]
            .translation
            .as_ref()
            .expect("translation reaches the API");
        assert_eq!(translation.text, "全部完成。");
        assert_eq!(translation.language, "cmn");
        assert_eq!(translation.language_name, "Chinese");
        assert_eq!(api[0].content, "All done.");
        assert!(api[1].translation.is_none());
    }

    #[tokio::test]
    async fn streamed_reasoning_reaches_the_message_it_precedes_after_reload() {
        let dir = tempdir().expect("temp dir should be created");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db should open");
        let session_id = "session-thinking";
        db.create_session(session_id, None, None)
            .await
            .expect("session should be created");
        let fence = crate::db::RunFence {
            session_id: session_id.to_string(),
            run_id: "run-1".to_string(),
        };
        assert!(
            db.claim_session_run(&fence)
                .await
                .expect("run claim should succeed")
        );
        let at = Timestamp::now();
        let mut persister = TurnPersister::new(fence);
        persister.push_reasoning("plan the ");
        persister.push_reasoning("lookup");
        persister.push_assistant("Checking.".to_string(), at);
        persister.push_tool_event("call_1".to_string(), "start".to_string(), at);
        persister.push_tool_event("call_1".to_string(), "end".to_string(), at);
        persister.push_reasoning("思考 / 考える / 생각");
        persister.push_assistant("Done.".to_string(), at);
        persister.push_assistant("No reasoning.".to_string(), at);
        persister.flush(&db).await.expect("turn should flush");

        let history = load_history_from_db(&db, session_id)
            .await
            .expect("history should load");
        let thinking: Vec<_> = history
            .messages()
            .iter()
            .map(|m| m.thinking.as_deref())
            .collect();
        assert_eq!(
            thinking,
            [
                Some("plan the lookup"),
                None,
                None,
                Some("思考 / 考える / 생각"),
                None
            ]
        );

        let rows = db.get_messages(session_id).await.expect("rows load");
        let api = crate::message_mapping::map_db_messages(&rows).expect("rows map");
        assert_eq!(api[0].thinking.as_deref(), Some("plan the lookup"));
        assert_eq!(api[1].thinking.as_deref(), Some("思考 / 考える / 생각"));
        assert_eq!(api[2].thinking, None);
    }

    #[tokio::test]
    async fn restored_entries_keep_their_emission_times() {
        let dir = tempdir().expect("temp dir should be created");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db should open");
        let session_id = "session-times";
        db.create_session(session_id, None, None)
            .await
            .expect("session should be created");

        let before_user = Timestamp::now();
        let user = ChatMessage::user("hello");
        let after_user = Timestamp::now();
        let user_at = user
            .timestamp
            .expect("a user message is stamped on receipt");
        assert!(before_user <= user_at && user_at <= after_user);
        db.append_chat_message(session_id, &user)
            .await
            .expect("user message should persist");

        // Emission times well before "now" prove the persister keeps the
        // stamp it was handed rather than taking its own at flush time.
        let tool_start_at: Timestamp = "2024-03-01T10:00:01.250Z".parse().expect("valid time");
        let tool_end_at: Timestamp = "2024-03-01T10:00:04.750Z".parse().expect("valid time");
        let answer_at: Timestamp = "2024-03-01T10:00:06.500Z".parse().expect("valid time");
        let fence = crate::db::RunFence {
            session_id: session_id.to_string(),
            run_id: "run-1".to_string(),
        };
        assert!(
            db.claim_session_run(&fence)
                .await
                .expect("run claim should succeed")
        );
        let mut persister = TurnPersister::new(fence);
        persister.push_tool_event("call_1".to_string(), "start".to_string(), tool_start_at);
        persister.push_tool_event("call_1".to_string(), "end".to_string(), tool_end_at);
        persister.push_assistant("done".to_string(), answer_at);
        persister.flush(&db).await.expect("turn should flush");

        let history = load_history_from_db(&db, session_id)
            .await
            .expect("history should load");
        let times: Vec<_> = history.messages().iter().map(|m| m.timestamp).collect();
        assert_eq!(
            times,
            [
                Some(user_at),
                Some(tool_start_at),
                Some(tool_end_at),
                Some(answer_at)
            ]
        );
    }

    async fn supervised_fixture(db: &ChatDb, session_id: &str) -> crate::db::RunFence {
        supervised_fixture_bot(db, "b1", session_id).await
    }

    /// `session_id` supervised by `bot_id` under a unique agent id.
    async fn supervised_fixture_bot(
        db: &ChatDb,
        bot_id: &str,
        session_id: &str,
    ) -> crate::db::RunFence {
        db.create_bot(crate::db::NewBotRow {
            id: bot_id,
            agent_id: &format!("swift-amber-{bot_id}"),
            name: "Bot",
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: &may_protocol::bot::BotApprovalPolicy::default(),
        })
        .await
        .expect("bot");
        db.register_bot_supervised_session(bot_id, session_id)
            .await
            .expect("supervise");
        let fence = crate::db::RunFence {
            session_id: session_id.to_string(),
            run_id: "run-1".to_string(),
        };
        assert!(db.claim_session_run(&fence).await.expect("claim"));
        fence
    }

    fn recorded_wake() -> (crate::bot::BotWakeFn, Arc<Mutex<Vec<String>>>) {
        let woken = Arc::new(Mutex::new(Vec::new()));
        let woken_clone = Arc::clone(&woken);
        (
            Arc::new(move |bot_id: &str| {
                woken_clone
                    .lock()
                    .expect("woken lock")
                    .push(bot_id.to_string());
            }),
            woken,
        )
    }

    async fn session_event_bodies(db: &ChatDb, bot_id: &str) -> Vec<String> {
        db.pending_bot_inbox(bot_id)
            .await
            .expect("inbox")
            .into_iter()
            .filter(|entry| entry.kind == may_protocol::bot::BotInboxKind::SessionEvent)
            .map(|entry| entry.body)
            .collect()
    }

    #[tokio::test]
    async fn a_completed_supervised_turn_reports_once_and_wakes_its_bot() {
        let dir = tempdir().expect("temp dir should be created");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db should open");
        let session_id = "session-supervised";
        db.create_session(session_id, None, None)
            .await
            .expect("session");
        let fence = supervised_fixture(&db, session_id).await;
        let (wake, woken) = recorded_wake();

        let mut persister = TurnPersister::for_turn(fence.clone(), None, wake);
        let at = Timestamp::now();
        persister.push_assistant("All set.".to_string(), at);
        persister.push_turn_end(
            &TurnEndRecord::new(TurnEndKind::Completed),
            Timestamp::now(),
        );
        persister.flush(&db).await.expect("flush");

        assert_eq!(woken.lock().expect("woken").as_slice(), ["b1"]);
        let bodies = session_event_bodies(&db, "b1").await;
        assert_eq!(bodies.len(), 1);
        assert!(
            bodies[0].contains("completed: All set."),
            "body: {}",
            bodies[0]
        );

        // A second write under the same key — a retry or the outer
        // fallback — meets the durable marker and inserts nothing.
        assert_eq!(
            db.report_supervised_turn_as_run(
                &fence,
                &crate::db::BotSessionReport {
                    turn_key: "run:run-1".to_string(),
                    outcome: crate::db::BotSessionReportOutcome::Completed,
                    pending_entry_id: None,
                    detail: None,
                },
            )
            .await
            .expect("second report"),
            None,
            "the durable marker deduplicates the second write"
        );
        assert_eq!(session_event_bodies(&db, "b1").await.len(), 1);
    }

    #[tokio::test]
    async fn failed_and_cancelled_supervised_turns_report_their_outcome() {
        let dir = tempdir().expect("temp dir should be created");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db should open");
        db.create_session("s-fail", None, None)
            .await
            .expect("session");
        db.create_session("s-stop", None, None)
            .await
            .expect("session");
        let fence_fail = supervised_fixture_bot(&db, "b1", "s-fail").await;
        let fence_stop = supervised_fixture_bot(&db, "b2", "s-stop").await;
        let (wake, woken) = recorded_wake();

        let mut persister = TurnPersister::for_turn(fence_fail, None, wake.clone());
        persister.push_turn_end(
            &TurnEndRecord::failed("provider exploded"),
            Timestamp::now(),
        );
        persister.flush(&db).await.expect("failed flush");

        let mut persister = TurnPersister::for_turn(fence_stop, None, wake);
        persister.push_turn_end(
            &TurnEndRecord::new(TurnEndKind::Interrupted),
            Timestamp::now(),
        );
        persister.flush(&db).await.expect("cancelled flush");

        let bodies = session_event_bodies(&db, "b1").await;
        let bodies2 = session_event_bodies(&db, "b2").await;
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies2.len(), 1);
        assert!(bodies[0].contains("failed: provider exploded"));
        assert!(bodies2[0].contains("was cancelled"));
        assert_eq!(woken.lock().expect("woken").as_slice(), ["b1", "b2"]);
    }

    #[tokio::test]
    async fn paused_and_daemon_exit_turns_never_report() {
        let dir = tempdir().expect("temp dir should be created");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db should open");
        db.create_session("s-pause", None, None)
            .await
            .expect("session");
        db.create_session("s-exit", None, None)
            .await
            .expect("session");
        let fence_pause = supervised_fixture_bot(&db, "b1", "s-pause").await;
        let fence_exit = supervised_fixture_bot(&db, "b2", "s-exit").await;
        let (wake, woken) = recorded_wake();

        let mut persister = TurnPersister::for_turn(fence_pause, None, wake.clone());
        persister.push_turn_end(&TurnEndRecord::new(TurnEndKind::Paused), Timestamp::now());
        persister.flush(&db).await.expect("paused flush");

        let mut persister = TurnPersister::for_turn(fence_exit, None, wake);
        persister.push_turn_end(
            &TurnEndRecord::new(TurnEndKind::DaemonExit),
            Timestamp::now(),
        );
        persister.flush(&db).await.expect("daemon exit flush");

        assert_eq!(session_event_bodies(&db, "b1").await, Vec::<String>::new());
        assert_eq!(session_event_bodies(&db, "b2").await, Vec::<String>::new());
        assert_eq!(*woken.lock().expect("woken"), Vec::<String>::new());
    }

    #[tokio::test]
    async fn an_unsupervised_turn_reports_nothing() {
        let dir = tempdir().expect("temp dir should be created");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db should open");
        let session_id = "session-plain";
        db.create_session(session_id, None, None)
            .await
            .expect("session");
        let fence = crate::db::RunFence {
            session_id: session_id.to_string(),
            run_id: "run-1".to_string(),
        };
        assert!(db.claim_session_run(&fence).await.expect("claim"));
        let (wake, woken) = recorded_wake();

        let mut persister = TurnPersister::for_turn(fence, None, wake);
        persister.push_turn_end(
            &TurnEndRecord::new(TurnEndKind::Completed),
            Timestamp::now(),
        );
        persister.flush(&db).await.expect("flush");
        assert_eq!(*woken.lock().expect("woken"), Vec::<String>::new());
        assert_eq!(session_event_bodies(&db, "b1").await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn flush_is_atomic_on_mid_batch_failure_and_retains_pending_for_retry() {
        let dir = tempdir().expect("temp dir should be created");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db should open");
        let session_id = "session-atomic-flush";
        db.create_session(session_id, None, None)
            .await
            .expect("session should be created");
        let fence = crate::db::RunFence {
            session_id: session_id.to_string(),
            run_id: "run-1".to_string(),
        };
        assert!(db.claim_session_run(&fence).await.expect("claim"));

        // Abort on the second message insert so a non-transactional loop would
        // leave the first message committed and lose `self.pending`.
        db.execute_for_test(
            "CREATE TRIGGER abort_second_msg BEFORE INSERT ON messages WHEN NEW.content = 'second' BEGIN SELECT RAISE(ABORT, 'mid-turn failure'); END;",
        )
        .await
        .expect("trigger created");

        let at = Timestamp::now();
        let mut persister = TurnPersister::new(fence);
        persister.push_assistant("first".to_string(), at);
        persister.push_assistant("second".to_string(), at);

        assert!(persister.flush(&db).await.is_err());
        let rows_after_fail = db.get_messages(session_id).await.expect("rows");
        assert!(
            rows_after_fail.is_empty(),
            "single-transaction flush must roll back earlier rows on mid-batch error"
        );

        db.execute_for_test("DROP TRIGGER abort_second_msg;")
            .await
            .expect("trigger dropped");
        let last_id = persister
            .flush(&db)
            .await
            .expect("retained pending messages must flush on retry");
        assert!(last_id.is_some());
        let rows = db.get_messages(session_id).await.expect("rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].content, "first");
        assert_eq!(rows[1].content, "second");
    }
}
