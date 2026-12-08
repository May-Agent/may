//! What one attempt of a turn does with each event its agent run emits.
//!
//! [`aither_agent::Run::drive`] hands every event to [`TurnEvents::handle`]
//! while the run keeps going, so a handler that waits on something the run
//! holds (the database, a client) never stalls it. The handler streams the
//! event to the clients, buffers the turn for persistence and tracks what
//! the turn did; a [`TurnStop`] ends the run between events.

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Instant;

use aither_agent::{AgentEvent, OutputKind, RequestOutcome, TimedEvent, ToolOrigin};
use aither_core::LanguageModel as _;
use aither_core::llm::Usage;

use super::request_ledger::RequestLedger;
use super::turn_persister::TurnPersister;
use super::{
    ChatSink, PendingToolStream, SinkToolEvent, check_tasks_update, clear_terminal_runtime_state,
    closes_reasoning_phase, emit_speed, enforce_issue_ownership, log_first_agent_event,
    log_first_text_event, log_first_visible_tool_event, mark_run_running,
    normalize_tool_delta_for_sink, normalize_tool_start_for_sink, project_tool_summary_for_sink,
    record_request_log, record_tool_interval, segment_emitted_at, set_terminal_runtime_state,
};
use crate::command_reading::CommandReading;
use crate::db::ChatDbError;
use crate::decode_meter::DecodeMeter;
use crate::session::{
    MessageTranslation, SessionId, SessionPaths, SessionRunGuard, TerminalRuntimeState,
};
use crate::state::DaemonState;
use crate::terminal_parsing::update_terminal_snapshot_from_tool_event;
use crate::tool_summary::ToolSummary;
use crate::types::{TerminalStateSnapshot, ToolEventRecord};

/// Why a turn's run stopped before it finished.
#[derive(Debug)]
pub enum TurnStop {
    /// The run was cancelled, or its client went away; the reason is logged.
    Cancelled(&'static str),
    /// The agent reported an error event.
    Failed(aither_agent::AgentError),
    /// The turn's state could not be stored.
    Persist(ChatDbError),
}

/// What an attempt of a turn knows and has done, as its run's events arrive.
pub struct TurnEvents<'t, 's, S> {
    pub state: &'t Arc<DaemonState>,
    pub guard: &'t SessionRunGuard,
    pub sink: &'s mut S,
    pub session_id: &'t SessionId,
    pub assistant_id: &'t str,
    pub session_paths: &'t SessionPaths,
    /// Where the agent's terminal commands run: the directory a call's
    /// reading places an edit's hunks in.
    pub workdir: &'t std::path::Path,
    /// Whether this session is non-interactive (`may "<prompt>"`): disables
    /// fast-model title fallback so no tokens are spent on UI titles nobody reads.
    pub non_interactive: bool,
    pub started_at: Instant,
    /// Whether the request asked the provider for reasoning text, which arms
    /// the reasoning phase at every tool-result boundary.
    pub reasoning_display: bool,
    /// `Some` while a model call is in its reasoning phase: the instant the
    /// phase began, measured as user-perceived wait.
    pub reasoning_phase: Option<Instant>,
    /// The model's context window, sent to clients with each usage.
    pub context_window: Option<u32>,
    /// The provider and model the turn's requests go to.
    pub provider_id: &'t str,
    pub model: &'t str,
    /// The prompt prefix of the request in flight, until its usage arrives
    /// and the two are measured against the route's cache.
    pub request_prefix: Option<aither_agent::context::PromptPrefix>,
    /// The newest request's usage: the context the window holds now.
    pub usage: Usage,
    pub ledger: RequestLedger<'t>,
    pub decode_meter: DecodeMeter,
    /// The agent's model, whose vocabulary counts the streamed text.
    pub counting_model: crate::agent::ProviderLlm,
    pub last_speed_emit: Option<Instant>,
    /// The current text segment, flushed on tool calls.
    pub segment_text: String,
    /// Emission time of the newest text chunk in `segment_text`.
    pub segment_at: Option<jiff::Timestamp>,
    /// The translation of `segment_text`, when the reply drifted from the
    /// communication language.
    pub segment_translation: Option<MessageTranslation>,
    /// Emission time of the newest agent event.
    pub last_event_at: Option<jiff::Timestamp>,
    /// The whole assistant text.
    pub full_text: String,
    pub reasoning_text: String,
    /// How much of `reasoning_text` belongs to model responses that finished:
    /// what follows is the response in flight, which a retry discards.
    pub reasoning_floor: usize,
    pub terminal_snapshot: TerminalStateSnapshot,
    pub saw_tool_activity: bool,
    pub tool_arguments_by_id: HashMap<String, String>,
    /// The tool of each local call in flight, which its end event does not
    /// name.
    pub tool_names: HashMap<String, String>,
    /// The calls the provider runs itself: nothing is stored or shown for
    /// them, and their end arms the next reasoning phase.
    pub hosted_calls: std::collections::HashSet<String>,
    pub tool_started_at: HashMap<String, jiff::Timestamp>,
    pub pending_tool_streams: HashMap<String, PendingToolStream>,
    /// Pre-execution located readings cached per tool call id so `tool_end`
    /// keeps the pre-edit diff after the command has mutated files on disk.
    pub located_readings: HashMap<String, CommandReading>,
    pub last_todo_hash: Option<u64>,
    /// The tasks.md content the issue ownership rule accepted last.
    pub tasks_accepted: Option<String>,
    /// The `tasks` edit of each running terminal call and the `tasks.md` it
    /// started from, until the call ends and its card is built.
    pub tasks_edits: HashMap<String, (crate::tasks_md::edit::Op, String)>,
    pub turn_persister: TurnPersister,
    pub first_agent_event_seen: bool,
    pub first_visible_tool_seen: bool,
    pub first_text_seen: bool,
}

/// Reads a call that edits files again in the directory it runs in, so its
/// hunks carry absolute line numbers. The files are read before the call
/// runs, so they are still unedited.
async fn locate_reading(workdir: &std::path::Path, mut summary: ToolSummary) -> ToolSummary {
    if summary
        .reading
        .as_ref()
        .is_some_and(CommandReading::updates_files)
        && let Some(script) = summary.script.clone()
    {
        let workdir = workdir.to_path_buf();
        summary.reading =
            Some(blocking::unblock(move || CommandReading::of_in(&script, &workdir)).await);
    }
    summary
}

impl<S: ChatSink> TurnEvents<'_, '_, S> {
    /// Remembers the `tasks.md` a terminal call that edits it starts from. A
    /// script with several edits has no card: its changes cannot be told
    /// apart.
    async fn note_tasks_edit(&mut self, id: &str, arguments: &str) {
        let Some(script) = serde_json::from_str::<serde_json::Value>(arguments)
            .ok()
            .and_then(|value| value.get("script")?.as_str().map(str::to_owned))
        else {
            return;
        };
        let reading = CommandReading::of(&script);
        let mut edits = reading.tasks_edits();
        let (Some(op), None) = (edits.next(), edits.next()) else {
            return;
        };
        let before = self
            .session_paths
            .tasks_content()
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        self.tasks_edits.insert(id.to_owned(), (op, before));
    }

    /// Builds, stores and publishes the card of a finished `tasks` call from
    /// the rows it changed.
    async fn finish_tasks_card(&mut self, id: &str) -> bool {
        let Some((op, before)) = self.tasks_edits.remove(id) else {
            return true;
        };
        let after = self
            .session_paths
            .tasks_content()
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        let Some(card) = crate::command_reading::Card::tasks(&op, &before, &after) else {
            return true;
        };
        super::cards::store(&self.state.db(), self.session_id.as_str(), id, Some(&card)).await;
        self.sink.on_tool_card(id, &card).await
    }

    /// Feeds streamed model output to the decode meter: counted with the
    /// model's vocabulary where it has one, estimated from its bytes
    /// otherwise.
    fn note_decoded(&mut self, text: &str) {
        match self.counting_model.count_text(text) {
            Some(tokens) => self.decode_meter.note_counted(tokens),
            None => self.decode_meter.note_output(text.len()),
        }
    }

    /// Whether the turn did anything beyond thinking: it started a tool
    /// call or produced response text.
    pub const fn took_action(&self) -> bool {
        self.saw_tool_activity
            || self.first_visible_tool_seen
            || self.first_text_seen
            || !self.terminal_snapshot.executions.is_empty()
            || !self.full_text.is_empty()
    }
}

/// How long `provider_id` keeps the conversation's prompt cache warm.
pub fn provider_cache_lifetime(
    state: &Arc<DaemonState>,
    provider_id: &str,
) -> crate::cache_lifetime::CacheLifetime {
    state
        .config
        .load()
        .provider
        .get(provider_id)
        .map_or_default(|instance| instance.cache_lifetime)
}

/// The prompt-cache block size `provider_id` publishes, `None` where it
/// publishes none.
fn provider_cache_block(
    state: &Arc<DaemonState>,
    provider_id: &str,
) -> Option<std::num::NonZeroU64> {
    state
        .config
        .load()
        .provider
        .get(provider_id)
        .map_or_else(
            || crate::config::ProviderType::from_id(provider_id),
            |instance| instance.resolve_type(provider_id),
        )
        .cache_block_tokens()
}

/// Measure a request against its route's prompt cache; a miss is logged and
/// persisted with its cause.
async fn record_prompt_cache(state: &Arc<DaemonState>, request: crate::db::PromptCacheRequest<'_>) {
    let (session_id, provider_id, model) = (request.session_id, request.provider_id, request.model);
    match state.db().observe_prompt_cache(request).await {
        Ok(Some(miss)) => tracing::warn!(
            session_id,
            provider_id,
            model,
            cause = %miss.cause,
            missed_tokens = miss.missed_tokens,
            read_tokens = miss.read_tokens,
            gap_ms = u64::try_from(miss.gap.as_millis()).unwrap_or(u64::MAX),
            diverged = ?miss.diverged,
            compacted = miss.since.rewrites.compacted,
            reassembled = miss.since.rewrites.reassembled,
            agent_rebuilt = miss.since.agent_rebuilt,
            model_switched = miss.since.model_switched,
            "prompt cache miss"
        ),
        Ok(None) => {}
        Err(error) => tracing::warn!(error = %error, "failed to record the prompt cache"),
    }
}

impl<S: ChatSink> TurnEvents<'_, '_, S> {
    /// Handles one event of the run.
    pub async fn handle(&mut self, timed: TimedEvent) -> ControlFlow<TurnStop> {
        // A subagent's events ride its parent's stream; the subagent tracker
        // shows them, so the turn neither stores nor streams them.
        if !timed.agent.is_main() {
            return ControlFlow::Continue(());
        }
        // The first visible output of a call closes the pending reasoning
        // phase; its marker goes out before the event.
        if closes_reasoning_phase(&timed.event)
            && let Some(started) = self.reasoning_phase.take()
            && !self
                .sink
                .on_reasoning_end(started.elapsed().as_secs_f64())
                .await
        {
            return ControlFlow::Break(TurnStop::Cancelled(
                "client disconnected during reasoning end",
            ));
        }
        self.sink.on_agent_event(&timed, self.context_window);
        let at = jiff::Timestamp::new(timed.at.as_second(), timed.at.subsec_nanosecond())
            .expect("valid timestamp");
        let event = timed.event;
        self.last_event_at = Some(at);
        // A browser takeover reaches the turn as the cancellation
        // `browser_takeover_start` issues; the run loop classifies that stop
        // as a takeover pause once the stream ends, so no event polls for it.
        match self.event(at, event).await {
            Ok(ControlFlow::Continue(())) => ControlFlow::Continue(()),
            Ok(ControlFlow::Break(stop)) => ControlFlow::Break(stop),
            Err(error) => ControlFlow::Break(TurnStop::Persist(error)),
        }
    }

    /// Handles a fact about one of the session's jobs, which the agent read
    /// before the next event of the run: a command detached, or ended and
    /// reported to the model.
    pub async fn job_fact(&mut self, fact: crate::agent::JobFact) -> ControlFlow<TurnStop> {
        let shown = match fact {
            crate::agent::JobFact::Started {
                pid,
                output_preview,
                output_file,
            } => {
                self.saw_tool_activity = true;
                set_terminal_runtime_state(
                    self.state,
                    self.session_id.as_str(),
                    TerminalRuntimeState {
                        pid: Some(pid),
                        output_file: Some(output_file),
                        output_preview: Some(output_preview),
                        input_notice: None,
                    },
                )
                .await
            }
            crate::agent::JobFact::Ended { .. } => {
                self.saw_tool_activity = true;
                self.reasoning_phase = self.reasoning_display.then(Instant::now);
                match clear_terminal_runtime_state(self.state, self.session_id.as_str()).await {
                    Ok(()) => mark_run_running(self.state, self.guard.fence()).await,
                    Err(error) => Err(error),
                }
            }
        };
        match shown {
            Ok(()) => ControlFlow::Continue(()),
            Err(error) => ControlFlow::Break(TurnStop::Persist(error)),
        }
    }

    /// Ends the reasoning phase a run that failed left open, the way the
    /// failure's own event would have.
    pub async fn close_reasoning_phase(&mut self) -> ControlFlow<TurnStop> {
        if let Some(started) = self.reasoning_phase.take()
            && !self
                .sink
                .on_reasoning_end(started.elapsed().as_secs_f64())
                .await
        {
            return ControlFlow::Break(TurnStop::Cancelled(
                "client disconnected during reasoning end",
            ));
        }
        ControlFlow::Continue(())
    }

    fn log_first_agent_event(&mut self, kind: &'static str) {
        log_first_agent_event(
            &mut self.first_agent_event_seen,
            &self.started_at,
            self.session_id.as_str(),
            self.assistant_id,
            kind,
        );
    }

    fn log_first_visible_tool_event(&mut self, id: &str, name: &str, origin: &'static str) {
        log_first_visible_tool_event(
            &mut self.first_visible_tool_seen,
            &self.started_at,
            self.session_id.as_str(),
            self.assistant_id,
            id,
            name,
            origin,
        );
    }

    /// Flushes the current text segment into the turn as an assistant
    /// message of its own.
    fn flush_segment(&mut self) {
        if !self.segment_text.trim().is_empty() {
            self.turn_persister.push_assistant(
                std::mem::take(&mut self.segment_text),
                segment_emitted_at(self.segment_at),
            );
            if let Some(translation) = self.segment_translation.take() {
                self.turn_persister.translate_last(translation);
            }
        }
    }

    /// Forgets what the response in flight streamed so far: its text, its
    /// reasoning and the tool calls it began to stream. The replacement
    /// starts a reasoning phase of its own.
    fn discard_attempt(&mut self) {
        let kept = self.full_text.len().saturating_sub(self.segment_text.len());
        self.full_text.truncate(kept);
        self.segment_text.clear();
        self.segment_at = None;
        self.segment_translation = None;
        self.reasoning_text.truncate(self.reasoning_floor);
        self.pending_tool_streams.clear();
        self.reasoning_phase = self.reasoning_display.then(Instant::now);
        self.decode_meter.note_boundary();
    }

    async fn emit_speed(&mut self, stopped: &'static str) -> ControlFlow<TurnStop> {
        if emit_speed(self.sink, &self.decode_meter, &mut self.last_speed_emit).await {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(TurnStop::Cancelled(stopped))
        }
    }

    async fn event(
        &mut self,
        at: jiff::Timestamp,
        event: AgentEvent,
    ) -> Result<ControlFlow<TurnStop>, ChatDbError> {
        const TOOL_STREAM: &str = "client disconnected during tool stream";
        match event {
            AgentEvent::BlockDelta {
                kind: OutputKind::Reasoning,
                text,
                ..
            } => {
                self.log_first_agent_event("reasoning");
                self.reasoning_text.push_str(&text);
                self.turn_persister.push_reasoning(&text);
                if !self.sink.on_reasoning(&text).await {
                    return Ok(ControlFlow::Break(TurnStop::Cancelled(
                        "client disconnected during reasoning stream",
                    )));
                }
                self.note_decoded(&text);
                Ok(self
                    .emit_speed("client disconnected during reasoning stream")
                    .await)
            }
            AgentEvent::BlockDelta {
                kind: OutputKind::Text,
                text,
                ..
            } => {
                self.log_first_agent_event("text");
                log_first_text_event(
                    &mut self.first_text_seen,
                    &self.started_at,
                    self.session_id.as_str(),
                    self.assistant_id,
                );
                self.segment_text.push_str(&text);
                self.segment_at = Some(at);
                self.full_text.push_str(&text);
                if !self.sink.on_text(&text).await {
                    return Ok(ControlFlow::Break(TurnStop::Cancelled(
                        "client disconnected during text stream",
                    )));
                }
                self.note_decoded(&text);
                Ok(self
                    .emit_speed("client disconnected during text stream")
                    .await)
            }
            AgentEvent::RequestStarted { prefix, .. } => {
                self.request_prefix = Some(prefix);
                if !self
                    .sink
                    .on_stage(crate::client::TurnStage::WaitingForModel)
                    .await
                {
                    return Ok(ControlFlow::Break(TurnStop::Cancelled(
                        "client disconnected before model request",
                    )));
                }
                Ok(ControlFlow::Continue(()))
            }
            AgentEvent::RequestEnded { usage, outcome, .. } => {
                if let Some(usage) = usage {
                    self.request_usage(usage).await;
                }
                // The response stream broke after it opened and the same
                // request is sent again: what streamed since it was sent is
                // the broken attempt's, which neither the conversation nor
                // the stored turn keeps. Clients drop what they rendered of
                // it and show the wait.
                if let RequestOutcome::Retrying {
                    error,
                    retry,
                    delay,
                    ..
                } = outcome
                {
                    self.discard_attempt();
                    let until = jiff::Timestamp::now()
                        .checked_add(delay)
                        .expect("a retry delay is far below the timestamp range");
                    if !self.sink.on_retract().await
                        || !self
                            .sink
                            .on_hold(
                                crate::client::HoldReason::Retry { until, retry },
                                &error.to_string(),
                            )
                            .await
                    {
                        return Ok(ControlFlow::Break(TurnStop::Cancelled(
                            "client disconnected during a response retry",
                        )));
                    }
                }
                Ok(ControlFlow::Continue(()))
            }
            AgentEvent::ToolCallDelta {
                call,
                name,
                arguments_fragment,
                ..
            } => {
                let id = call.as_str().to_owned();
                self.log_first_agent_event("tool_delta");
                tracing::trace!(
                    target: "may::chat::tool_delta",
                    id = %id,
                    name = %name,
                    fragment = %arguments_fragment,
                    "incoming ToolCallDelta from aither"
                );
                self.note_decoded(&arguments_fragment);
                if let ControlFlow::Break(stop) = self.emit_speed(TOOL_STREAM).await {
                    return Ok(ControlFlow::Break(stop));
                }
                let delivered = match normalize_tool_delta_for_sink(
                    &mut self.pending_tool_streams,
                    &id,
                    &name,
                    &arguments_fragment,
                ) {
                    SinkToolEvent::Start {
                        id,
                        name,
                        arguments,
                    } => {
                        self.log_first_visible_tool_event(&id, &name, "synthetic_start_from_delta");
                        let summary = project_tool_summary_for_sink(
                            &self.pending_tool_streams,
                            &id,
                            &name,
                            Some(arguments.as_str()),
                            false,
                        );
                        let summary = locate_reading(self.workdir, summary).await;
                        self.sink
                            .on_tool_start(&id, &name, &arguments, summary)
                            .await
                    }
                    SinkToolEvent::Delta {
                        id,
                        name,
                        arguments_fragment,
                    } => {
                        let summary = project_tool_summary_for_sink(
                            &self.pending_tool_streams,
                            &id,
                            &name,
                            None,
                            false,
                        );
                        let summary = locate_reading(self.workdir, summary).await;
                        self.sink
                            .on_tool_delta(&id, &name, &arguments_fragment, summary)
                            .await
                    }
                };
                Ok(if delivered {
                    ControlFlow::Continue(())
                } else {
                    ControlFlow::Break(TurnStop::Cancelled(TOOL_STREAM))
                })
            }
            AgentEvent::ToolCallStarted {
                origin: ToolOrigin::Hosted,
                call,
                ..
            } => {
                self.hosted_calls.insert(call.as_str().to_owned());
                self.decode_meter.note_boundary();
                Ok(ControlFlow::Continue(()))
            }
            AgentEvent::ToolCallStarted {
                call,
                name,
                arguments,
                ..
            } => {
                let id = call.as_str().to_owned();
                let arguments = arguments.to_string();
                self.log_first_agent_event("tool_start");
                self.saw_tool_activity = true;
                // Args that never streamed as deltas still count as decoded
                // output.
                let streamed = self
                    .pending_tool_streams
                    .get(&id)
                    .map_or(0, |pending| pending.buffered_arguments.len());
                self.decode_meter
                    .note_output(arguments.len().saturating_sub(streamed));
                self.decode_meter.note_boundary();
                if matches!(
                    name.as_str(),
                    "terminal" | "terminal_input" | "terminal_read"
                ) {
                    mark_run_running(self.state, self.guard.fence()).await?;
                }
                // Buffer accumulated text segment before the tool call.
                self.flush_segment();

                // The reading is stored with the call: a located edit's line
                // numbers and pre-edit diffs come from files the call changes
                // before it runs.
                let start_event = normalize_tool_start_for_sink(
                    &mut self.pending_tool_streams,
                    &id,
                    &name,
                    &arguments,
                );
                let summary = project_tool_summary_for_sink(
                    &self.pending_tool_streams,
                    &id,
                    &name,
                    Some(arguments.as_str()),
                    false,
                );
                let summary = locate_reading(self.workdir, summary).await;
                if let Some(reading) = summary.reading.clone() {
                    self.located_readings.insert(id.clone(), reading.clone());
                    // Mode 3 (`pattern_with_fast_fallback`): when a sandboxed
                    // terminal call was not recognised by local heuristics, ask
                    // the fast-tier model asynchronously for a short title and
                    // stream/persist the updated reading.
                    if name == "terminal"
                        && !summary.unsandboxed
                        && summary
                            .description
                            .as_deref()
                            .is_none_or(|desc| desc.trim().is_empty())
                        && reading.summary.is_none()
                        && reading.generated_title.is_none()
                        && let Some(script) = summary.script.clone()
                    {
                        let mode = self
                            .state
                            .config_snapshot()
                            .preferences
                            .tool_description_mode;
                        if mode.fast_model_fallback(self.non_interactive) {
                            let state = Arc::clone(self.state);
                            let session_id = self.session_id.as_str().to_owned();
                            let call_id = id.clone();
                            let updated_readings = self.turn_persister.updated_readings();
                            let mut base_reading = reading;
                            self.state.tokio_handle.spawn(async move {
                                let config = (*state.config_snapshot()).clone();
                                let redactor = crate::secrets::SecretRedactor::new(&state.may_dir);
                                let Some(title) = crate::agent::generate_tool_title(
                                    crate::agent::Providers::new(&config, &state.pushed_providers),
                                    &script,
                                    &redactor,
                                )
                                .await
                                else {
                                    return;
                                };
                                base_reading.generated_title = Some(title);
                                updated_readings
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .insert(call_id.clone(), base_reading.clone());
                                if let Err(error) = state
                                    .db()
                                    .set_tool_event_reading(&session_id, &call_id, &base_reading)
                                    .await
                                {
                                    tracing::warn!(
                                        %error,
                                        call_id,
                                        "failed to persist fast-model tool title"
                                    );
                                }
                                super::publish_tool_reading(
                                    &state.turn_hub,
                                    &session_id,
                                    "",
                                    &call_id,
                                    &base_reading,
                                );
                            });
                        }
                    }
                }
                let record = ToolEventRecord::Start {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                    reading: summary.reading.clone(),
                };
                let serialized = serde_json::to_string(&record)
                    .map_err(|e| ChatDbError::Storage(e.to_string()))?;
                self.turn_persister
                    .push_tool_event(id.clone(), serialized, at);
                update_terminal_snapshot_from_tool_event(&mut self.terminal_snapshot, &record);
                self.tool_arguments_by_id
                    .insert(id.clone(), arguments.clone());
                self.tool_names.insert(id.clone(), name.clone());
                self.tool_started_at.insert(id.clone(), at);
                if name == "terminal" {
                    self.note_tasks_edit(&id, &arguments).await;
                }
                match start_event {
                    Some(SinkToolEvent::Start {
                        id,
                        name,
                        arguments,
                    }) => {
                        self.log_first_visible_tool_event(&id, &name, "canonical_start");
                        if !self
                            .sink
                            .on_tool_start(&id, &name, &arguments, summary)
                            .await
                        {
                            return Ok(ControlFlow::Break(TurnStop::Cancelled(TOOL_STREAM)));
                        }
                    }
                    Some(SinkToolEvent::Delta {
                        id,
                        name,
                        arguments_fragment,
                    }) => {
                        if let Some(reading) = &summary.reading
                            && !self.sink.on_tool_reading(&id, reading).await
                        {
                            return Ok(ControlFlow::Break(TurnStop::Cancelled(TOOL_STREAM)));
                        }
                        if !self
                            .sink
                            .on_tool_delta(&id, &name, &arguments_fragment, summary)
                            .await
                        {
                            return Ok(ControlFlow::Break(TurnStop::Cancelled(TOOL_STREAM)));
                        }
                    }
                    None => {
                        if let Some(reading) = &summary.reading
                            && !self.sink.on_tool_reading(&id, reading).await
                        {
                            return Ok(ControlFlow::Break(TurnStop::Cancelled(TOOL_STREAM)));
                        }
                    }
                }
                Ok(ControlFlow::Continue(()))
            }
            // The provider reported the hosted call done; the next model
            // call may reason again.
            AgentEvent::ToolCallEnded { call, .. } if self.hosted_calls.remove(call.as_str()) => {
                self.reasoning_phase = self.reasoning_display.then(Instant::now);
                Ok(ControlFlow::Continue(()))
            }
            AgentEvent::ToolCallEnded { call, result, .. } => {
                let id = call.as_str().to_owned();
                let name = self.tool_names.remove(&id).unwrap_or_default();
                self.log_first_agent_event("tool_end");
                self.saw_tool_activity = true;
                // A refusal the policy recorded is persisted with the end:
                // the reloaded transcript shows it as a notice, not a failure.
                let refused = self.state.runtime_service.refused_reads().peek(&call);
                let result_text = result.render_for_model();
                if let Some(cause) = crate::disk_exhaustion::classify_error_text(&result_text) {
                    self.state
                        .pending_transcripts
                        .arm_alert(self.session_id.as_str(), cause);
                }
                let record = ToolEventRecord::End {
                    id: id.clone(),
                    name: name.clone(),
                    result: result.clone(),
                    refused,
                };
                let serialized = serde_json::to_string(&record)
                    .map_err(|e| ChatDbError::Storage(e.to_string()))?;
                self.turn_persister
                    .push_tool_event(id.clone(), serialized, at);
                update_terminal_snapshot_from_tool_event(&mut self.terminal_snapshot, &record);
                if let Some(started) = self.tool_started_at.remove(&id) {
                    record_tool_interval(self.state, self.session_id.as_str(), started, at).await;
                }
                let arguments = self.tool_arguments_by_id.remove(&id);
                let mut summary = project_tool_summary_for_sink(
                    &self.pending_tool_streams,
                    &id,
                    &name,
                    arguments.as_deref(),
                    true,
                );
                if let Some(reading) = self.located_readings.remove(&id) {
                    summary.reading = Some(reading);
                }
                self.pending_tool_streams.remove(&id);
                if !self
                    .sink
                    .on_tool_end(&id, &name, arguments.as_deref(), &result, refused, summary)
                    .await
                {
                    return Ok(ControlFlow::Break(TurnStop::Cancelled(TOOL_STREAM)));
                }

                // A tasks.md change that takes an issue another agent owns is
                // reverted before anyone reads it.
                enforce_issue_ownership(self.state, self.session_id, &mut self.tasks_accepted)
                    .await;
                if !self.finish_tasks_card(&id).await {
                    return Ok(ControlFlow::Break(TurnStop::Cancelled(TOOL_STREAM)));
                }
                // Check if tasks.md changed after tool execution.
                if let Some(rows) =
                    check_tasks_update(self.session_paths, &mut self.last_todo_hash).await
                    && !self.sink.on_todo_update(rows).await
                {
                    return Ok(ControlFlow::Break(TurnStop::Cancelled(
                        "client disconnected during todo update",
                    )));
                }
                // A tool result is the boundary after which the next call may
                // reason again.
                self.reasoning_phase = self.reasoning_display.then(Instant::now);
                Ok(ControlFlow::Continue(()))
            }
            // A resumed run arms the next call's reasoning phase.
            AgentEvent::RunStarted { .. } => {
                self.reasoning_phase = self.reasoning_display.then(Instant::now);
                Ok(ControlFlow::Continue(()))
            }
            // A reply without tool calls that the run follows with another
            // reply is stored as a message of its own.
            AgentEvent::TurnEnded { tool_calls, .. } => {
                if tool_calls == 0 {
                    self.flush_segment();
                }
                self.reasoning_floor = self.reasoning_text.len();
                Ok(ControlFlow::Continue(()))
            }
            _ => Ok(ControlFlow::Continue(())),
        }
    }

    /// Measures a finished request: its usage meters the decode, is logged
    /// and is the context the window holds now.
    async fn request_usage(&mut self, usage: Usage) {
        self.decode_meter.note_usage(usage.completion_tokens);
        record_request_log(self.state, self.ledger.completed(&usage, Instant::now())).await;
        if let Some(prefix) = self.request_prefix.take() {
            record_prompt_cache(
                self.state,
                crate::db::PromptCacheRequest {
                    session_id: self.session_id.as_str(),
                    provider_id: self.provider_id,
                    model: self.model,
                    at: jiff::Timestamp::now(),
                    usage: &usage,
                    prefix,
                    lifetime: provider_cache_lifetime(self.state, self.provider_id),
                    published_block: provider_cache_block(self.state, self.provider_id),
                },
            )
            .await;
        }
        self.usage = usage;
    }
}
