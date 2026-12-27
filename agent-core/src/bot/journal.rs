//! Durable per-batch operation journal for resident bots.
//!
//! `begin_bot_batch` registers an active batch; the run loop's `BotHooks`
//! then journals every mutating tool call before dispatch
//! (`begin_bot_operation`) and its outcome afterwards
//! (`finish_bot_operation`). On restart the recovered journal decides between
//! "resume with known results" and "stop, the result is uncertain" instead of
//! silently replaying effects.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use aither_core::llm::ToolResult;
use may_db::BotOperation;

/// Tools whose calls mutate outside state and therefore belong in the
/// journal. `read_agent`, `recall` and `schedule(action=list)` stay read-only
/// and are never journaled.
const READ_ONLY_TOOLS: &[&str] = &["read_agent", "recall"];

/// Whether a call to `name` with `arguments` changes outside state.
#[must_use]
pub fn is_mutating(name: &str, arguments: &serde_json::Value) -> bool {
    match name {
        "schedule" => !matches!(
            arguments.get("action").and_then(serde_json::Value::as_str),
            Some("list")
        ),
        other => !READ_ONLY_TOOLS.contains(&other),
    }
}

/// Compact canonical JSON with sorted object keys, so two spellings of the
/// same arguments hash to one dedup key.
fn normalized_arguments(arguments: &serde_json::Value) -> String {
    let mut canonical = arguments.clone();
    canonical.sort_all_objects();
    serde_json::to_string(&canonical).unwrap_or_else(|_| arguments.to_string())
}

/// One `bot_operations` row parsed once into typed form for recovery.
#[derive(Debug, Clone)]
pub struct RecoveredOperation {
    /// Journal call id (`may_{batch}_{seq}`).
    pub call_id: String,
    /// Tool name.
    pub name: String,
    /// Typed call arguments.
    pub arguments: serde_json::Value,
    /// Typed model-facing result (a `NULL` row never reaches this type).
    pub result: ToolResult,
    /// UTC timestamp the call was registered.
    pub started_at: String,
}

/// A `bot_operations` row that cannot become a [`RecoveredOperation`]: the
/// batch must stop instead of guessing at effect state.
#[derive(Debug)]
pub struct CorruptOperation {
    /// Row's journal call id.
    pub call_id: String,
    /// Decode failure.
    pub source: serde_json::Error,
}

/// Parses every finished `bot_operations` row once, in rowid order. A
/// `NULL`-result row (unknown effect) is checked by the caller first; rows
/// with malformed JSON are an error, never skipped into fake data.
pub fn parse_finished_operations(
    operations: &[BotOperation],
) -> Result<Vec<RecoveredOperation>, CorruptOperation> {
    operations
        .iter()
        .filter(|op| op.result_json.is_some())
        .map(|op| {
            let arguments: serde_json::Value =
                serde_json::from_str(&op.args_json).map_err(|source| CorruptOperation {
                    call_id: op.call_id.clone(),
                    source,
                })?;
            let result: ToolResult = serde_json::from_str(
                op.result_json.as_deref().unwrap_or_default(),
            )
            .map_err(|source| CorruptOperation {
                call_id: op.call_id.clone(),
                source,
            })?;
            Ok(RecoveredOperation {
                call_id: op.call_id.clone(),
                name: op.name.clone(),
                arguments,
                result,
                started_at: op.started_at.clone(),
            })
        })
        .collect()
}

/// Whether the journaled batch already delivered a successful reply to the
/// user (`send_message` targeting `to="user"` with a non-error result) —
/// sends to other targets and failed sends do not count.
#[must_use]
pub fn replied_to_user(operations: &[RecoveredOperation]) -> bool {
    operations.iter().any(|op| {
        op.name == "send_message"
            && op
                .arguments
                .get("to")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|to| to.trim().eq_ignore_ascii_case("user"))
            && !op.result.is_error()
    })
}

/// Per-batch journal state shared between the run loop and its `BotHooks`.
///
/// `replayed` maps `(tool name + normalized arguments)` to the result already
/// on record — seeded only from a recovered batch's finished operations — so
/// the model re-issuing a pre-interruption action inside the same batch gets
/// the recorded result back instead of a second real effect. Identical calls
/// inside a live batch or a different batch are never collapsed.
#[derive(Debug)]
pub struct BatchJournal {
    /// Batch this journal covers.
    pub batch_id: i64,
    /// Highest journal sequence issued so far (seeds `may_{batch}_{seq}`).
    seq: u64,
    /// provider call id → journal call ids in registration order.
    journal_ids: HashMap<String, VecDeque<String>>,
    /// `(name, normalized args)` → recorded result, for recovered batches.
    replayed: HashMap<(String, String), ToolResult>,
    /// provider call ids denied as replays, for `after_tool` to serve.
    pending_replace: HashMap<String, ToolResult>,
}

impl BatchJournal {
    /// Fresh journal for a newly begun batch: no recovered results.
    #[must_use]
    pub fn new(batch_id: i64) -> Self {
        Self {
            batch_id,
            seq: 0,
            journal_ids: HashMap::new(),
            replayed: HashMap::new(),
            pending_replace: HashMap::new(),
        }
    }

    /// Journal for a recovered batch: seeds replayable results and continues
    /// the `may_{batch}_{seq}` counter past the highest recorded marker so a
    /// second interruption never collides with earlier journal ids.
    #[must_use]
    pub fn recovered(batch_id: i64, operations: &[RecoveredOperation]) -> Self {
        let mut journal = Self::new(batch_id);
        for op in operations {
            if let Some(seq) = op
                .call_id
                .strip_prefix("may_")
                .and_then(|rest| rest.split('_').nth(1))
                .and_then(|digits| digits.parse::<u64>().ok())
            {
                journal.seq = journal.seq.max(seq);
            }
            journal.replayed.insert(
                (op.name.clone(), normalized_arguments(&op.arguments)),
                op.result.clone(),
            );
        }
        journal
    }

    /// Decides the fate of a proposed call: read-only calls pass through,
    /// calls identical to a finished operation of the same batch are marked
    /// for replay, everything else is journaled before dispatch.
    pub fn decide(
        &mut self,
        name: &str,
        provider_call_id: &str,
        arguments: &serde_json::Value,
    ) -> BatchCallDecision {
        if !is_mutating(name, arguments) {
            return BatchCallDecision::ReadOnly;
        }
        let key = (name.to_string(), normalized_arguments(arguments));
        if let Some(recorded) = self.replayed.get(&key) {
            self.pending_replace
                .insert(provider_call_id.to_string(), recorded.clone());
            return BatchCallDecision::Replayed;
        }
        self.seq += 1;
        let call_id = format!("may_{}_{}", self.batch_id, self.seq);
        self.journal_ids
            .entry(provider_call_id.to_string())
            .or_default()
            .push_back(call_id.clone());
        BatchCallDecision::Journal {
            batch_id: self.batch_id,
            call_id,
            args_json: serde_json::to_string(arguments).unwrap_or_else(|_| arguments.to_string()),
        }
    }

    /// The journal call id of `provider_call_id`'s oldest unconsumed call,
    /// without consuming it — a tool running right now needs its own id
    /// while `after_tool` still owns the pop.
    #[must_use]
    pub fn active_call_id(&self, provider_call_id: &str) -> Option<&str> {
        self.journal_ids
            .get(provider_call_id)
            .and_then(VecDeque::front)
            .map(String::as_str)
    }

    /// The journal call id registered for `provider_call_id`, if any.
    pub fn journal_call_id(&mut self, provider_call_id: &str) -> Option<String> {
        self.journal_ids
            .get_mut(provider_call_id)
            .and_then(VecDeque::pop_front)
    }

    /// The recorded result a replay-denied provider call id must surface.
    pub fn take_pending_replace(&mut self, provider_call_id: &str) -> Option<ToolResult> {
        self.pending_replace.remove(provider_call_id)
    }
}

/// The `before_tool` outcome classification for a proposed call.
pub enum BatchCallDecision {
    /// Read-only tool: not journaled.
    ReadOnly,
    /// A finished op with identical name+args exists: deny the call and have
    /// `after_tool` surface the recorded result instead.
    Replayed,
    /// A new mutating call: journal it under `call_id` before dispatch.
    Journal {
        /// Active batch the call belongs to.
        batch_id: i64,
        /// Journal call id (`may_{batch}_{seq}`).
        call_id: String,
        /// Serialized arguments.
        args_json: String,
    },
}

/// Shared journal cell: `Some` while a batch run is active.
pub type SharedJournal = Arc<Mutex<Option<BatchJournal>>>;

#[cfg(test)]
mod tests {
    use super::*;

    fn op(name: &str, args: &str, result: &str) -> BotOperation {
        BotOperation {
            batch_id: 1,
            call_id: "may_1_1".to_string(),
            name: name.to_string(),
            args_json: args.to_string(),
            result_json: Some(result.to_string()),
            started_at: "2026-07-01T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn replied_to_user_requires_user_target_and_success() {
        let ok = serde_json::to_string(&ToolResult::text("done")).expect("result");
        let err = serde_json::to_string(&ToolResult::error("boom")).expect("result");
        assert!(replied_to_user(
            &parse_finished_operations(&[op(
                "send_message",
                "{\"to\":\"user\",\"message\":\"hi\"}",
                &ok
            )])
            .expect("parse")
        ));
        assert!(!replied_to_user(
            &parse_finished_operations(&[op(
                "send_message",
                "{\"to\":\"delegate:abc\",\"message\":\"hi\"}",
                &ok
            )])
            .expect("parse")
        ));
        assert!(!replied_to_user(
            &parse_finished_operations(&[op(
                "send_message",
                "{\"to\":\"user\",\"message\":\"hi\"}",
                &err
            )])
            .expect("parse")
        ));
        assert!(!replied_to_user(
            &parse_finished_operations(&[op("create_session", "{}", &ok)]).expect("parse")
        ));
        // Surrounding whitespace and case do not matter for `user`.
        assert!(replied_to_user(
            &parse_finished_operations(&[op(
                "send_message",
                "{\"to\":\" User \",\"message\":\"hi\"}",
                &ok
            )])
            .expect("parse")
        ));
    }

    #[test]
    fn recovered_journal_continues_seq_and_dedups_identical_calls() {
        let ok = serde_json::to_string(&ToolResult::text("done")).expect("result");
        let mut older = op("send_message", "{\"to\":\"user\"}", &ok);
        older.call_id = "may_3_4".to_string();
        older.batch_id = 3;
        let recovered = parse_finished_operations(&[older]).expect("parse");
        let mut journal = BatchJournal::recovered(3, &recovered);
        // Identical call: replayed, not journaled.
        assert!(matches!(
            journal.decide(
                "send_message",
                "fresh-id",
                &serde_json::json!({"to": "user"})
            ),
            BatchCallDecision::Replayed
        ));
        // A new call continues the `may_{batch}_{seq}` sequence past 4.
        match journal.decide("create_session", "id-2", &serde_json::json!({})) {
            BatchCallDecision::Journal { call_id, .. } => {
                assert_eq!(call_id, "may_3_5");
            }
            _ => panic!("new work must be journaled"),
        }
    }

    #[test]
    fn corrupt_rows_fail_the_whole_parse() {
        let bad = op("send_message", "{not json", "\"done\"");
        assert!(
            parse_finished_operations(&[bad]).is_err(),
            "a corrupt row must never be skipped into fake data"
        );
    }
}
