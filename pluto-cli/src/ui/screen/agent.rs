//! Agent-event transitions for [`Screen`].
//!
//! Keeping these transitions separate from the composer and presentation state
//! makes the stream/tool lifecycle explicit without broadening `Screen`'s API.

use pluto_engine::agent::{AgentEvent, ToolBatchCall, ToolStatus};

use crate::ui::plan::{PlanExtractError, extract_plan_artifact};
use crate::ui::toolview;

use super::Screen;
use crate::ui::transcript::{ActivityDetail, ActivityState, LiveContent, ToolCallPreparation};

impl Screen {
    /// Escape against a real, still-running engine: request cancellation
    /// without declaring the turn over. The composer stays locked
    /// (`Screen::is_cancelling`) until `AgentEvent::PromptTurnCancelled` confirms
    /// the actor loop actually reached `Idle` — the old task can still be
    /// mid-flight (in-flight tool `JoinHandle`s, a not-yet-aborted LLM
    /// stream) and could still emit events between now and then.
    pub fn begin_cancel(&mut self) {
        // A rail with calls still in flight stays live. Cementing it here froze
        // those rows at `•` — cement is never revised, so their results had
        // nowhere to land and were re-pushed into the next rail, rendering the
        // same call twice. The calls are still running until `PromptTurnCancelled`
        // confirms otherwise, and `on_turn_cancelled` cements the final receipt
        // once they have resolved.
        if !self.transcript.has_unresolved_rail() {
            // Otherwise the spinner replaces the live region, and cementing
            // first keeps an interrupted answer or thought readable instead of
            // dropping it at the exact moment the user asks the agent to stop.
            self.transcript
                .cement_and_replace_live(LiveContent::Spinner {
                    label: "Cancelling".to_string(),
                    detail: None,
                });
        }
        self.turn.begin_cancelling();
    }

    pub fn on_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextChunk(chunk) => self.on_text_chunk(chunk),
            AgentEvent::ReasoningChunk(chunk) => self.on_reasoning_chunk(chunk),
            AgentEvent::ToolCallPreparing { name, args_bytes } => {
                self.on_tool_call_preparing(name, args_bytes)
            }
            AgentEvent::ApprovalRequested {
                request_id, calls, ..
            } => {
                self.transcript.clear_tool_call_preparation();
                if self.transcript.activity_detail() == ActivityDetail::Verbose {
                    self.transcript.cement_and_replace_live(LiveContent::Empty);
                } else if !matches!(self.transcript.live(), LiveContent::Activity(_)) {
                    // Overwriting the live region here discarded whatever it
                    // held — a partial answer streamed just before the approval
                    // landed vanished without ever reaching scrollback.
                    self.transcript
                        .cement_and_replace_live(LiveContent::Activity(ActivityState::new()));
                }
                self.show_root_approval(request_id, calls);
            }
            AgentEvent::ToolBatch {
                issuing_message_id,
                calls,
            } => {
                self.subagents.note_tool_batch(issuing_message_id, &calls);
                self.on_tool_batch(&calls);
            }
            AgentEvent::ToolStarted { id, name, args } => self.on_tool_started(id, name, args),
            AgentEvent::ToolResult {
                id,
                name,
                output,
                status,
            } => self.on_tool_result(&id, name, output, status),
            AgentEvent::StreamUsage {
                input_tokens,
                output_tokens,
                // The status line reports how full the window is and what the
                // session spent; the cached share changes neither. Bound and
                // dropped here rather than stored: a field kept "for later" is
                // a field no producer consumes, which is dead code behind an
                // `#[allow]` waiting to happen.
                cached_input_tokens: _,
                cache_write_tokens: _,
            } => self.tokens.record_usage(input_tokens, output_tokens),
            AgentEvent::AuxiliaryUsage { usage } => {
                if let Some(usage) = usage {
                    self.tokens
                        .record_auxiliary_usage(usage.input_tokens, usage.output_tokens);
                }
            }
            AgentEvent::ContextSnapshot(snapshot) => {
                if let Some(context_window) = snapshot.context_window_tokens {
                    self.tokens.set_context_limit(context_window);
                }
                self.context.update(snapshot);
            }
            AgentEvent::PromptTurnComplete { response } => {
                self.on_prompt_turn_complete();
                if self.selection.agent() == "plan" {
                    // The plan agent is also a conversational agent. Only a
                    // response that explicitly contains a valid final
                    // artifact opens the handoff; an ordinary discussion
                    // response has already been rendered and should end like
                    // any other completed turn.
                    match extract_plan_artifact(&response) {
                        Ok(artifact) => self.open_plan_handoff(artifact),
                        Err(PlanExtractError::NoPlanSection) => {}
                        // The model ended on a plan and the artifact was
                        // rejected. Say so: silence looks exactly like a
                        // handoff modal that failed to open.
                        Err(error) => self.transcript.cement(LiveContent::Notice(
                            format!(
                                "Plan handoff unavailable: {error}. Ask for the plan again as a final \"## Implementation Plan\" section."
                            ),
                        )),
                    }
                }
            }
            AgentEvent::ChildrenWaitStarted => {
                if !self.turn.is_busy() || self.turn.is_cancelling() {
                    return;
                }
                self.settle_live_region();
                self.turn.clear_reasoning_started();
                self.transcript.replace_live(LiveContent::WaitingChildren);
            }
            AgentEvent::ChildrenWaitEnded => {
                if !self.turn.is_busy()
                    || self.turn.is_cancelling()
                    || !matches!(self.transcript.live(), LiveContent::WaitingChildren)
                {
                    return;
                }
                self.turn.begin_model_request();
                self.transcript.replace_live(LiveContent::Spinner {
                    label: "Thinking".to_string(),
                    detail: Some(self.selection.spinner_detail()),
                });
            }
            AgentEvent::PromptTurnCancelled => self.on_prompt_turn_cancelled(),
            AgentEvent::SteerQueued { .. } => {}
            AgentEvent::SteerApplied { id } => self.apply_steer(&id),
            AgentEvent::SteerRejected { id, reason } => self.reject_steer(&id, reason),
            // `UiState` consumes model-switch acknowledgements so the screen
            // can commit only after engine acceptance. Keep this lower-level
            // event mapper exhaustive for callers that feed it directly.
            AgentEvent::ModelSwitchAccepted { .. }
            | AgentEvent::ModelSwitchRejected { .. }
            | AgentEvent::AgentSwitchAccepted { .. }
            | AgentEvent::AgentSwitchQueued { .. }
            | AgentEvent::AgentSwitchRejected { .. } => {}
            AgentEvent::Subagent { .. } => {}
            AgentEvent::BudgetExhausted { kind, limit, usage } => {
                self.cement_terminal(LiveContent::BudgetExhausted { kind, limit, usage })
            }
            AgentEvent::BudgetWarning(warning) => self
                .transcript
                .cement(LiveContent::Notice(warning.message().to_string())),
            AgentEvent::Error(message) => self.on_error(message),
            AgentEvent::Notice(message) => self.on_notice(message),
            AgentEvent::Progress(message) => self.on_progress(message),
            // The in-flight message belongs in the repainted status band; a
            // scrollback record is appended only once the outcome is known.
            AgentEvent::ContextCompacting => self.context.begin_compaction(),
            AgentEvent::ContextCompacted {
                reclaimed_bytes,
                covered_entries,
            } => {
                self.context.finish_compaction();
                self.on_progress(format!(
                    "Context summarized: {covered_entries} earlier entries replaced, {} KB reclaimed",
                    reclaimed_bytes / 1024
                ));
            }
            AgentEvent::ContextCompactionFailed {
                reason,
                elided,
                dropped,
            } => {
                self.context.finish_compaction();
                self.on_progress(format!(
                    "Context summarization failed — {}. Trimmed instead: \
                     elided {elided} tool results, dropped {dropped} messages.",
                    reason.message()
                ));
            }
        }
    }

    /// Append provider text to the live transcript. In phased mode, the first
    /// text chunk closes a live reasoning window into a durable duration
    /// receipt before Markdown starts; that ordering prevents the same thought
    /// from rendering both as a reasoning window and as a second transcript
    /// item.
    pub fn on_text_chunk(&mut self, chunk: String) {
        let has_text = !chunk.trim().is_empty();
        // A whitespace-only chunk starts no Markdown (`Transcript::push_text`
        // drops it), so collapsing on it would cement a receipt and end the
        // reasoning window with no answer text behind it.
        if has_text {
            self.close_compact_reasoning_window();
        }
        self.transcript.push_text(chunk);
        if has_text {
            self.turn.clear_reasoning_started();
            self.turn.note_model_update();
        }
        self.turn.mark_busy();
    }

    pub fn on_reasoning_chunk(&mut self, chunk: String) {
        let has_reasoning = !chunk.trim().is_empty();
        let opened_reasoning = self.transcript.push_reasoning(chunk);
        if opened_reasoning || (has_reasoning && self.turn.reasoning_started().is_none()) {
            self.turn.set_reasoning_started();
        }
        if has_reasoning {
            self.turn.note_model_update();
        }
        self.turn.mark_busy();
    }

    /// End the current compact reasoning phase at every boundary that can
    /// follow it. Keeping the clock reset beside the transcript transition
    /// prevents tool and answer paths from drifting apart.
    fn close_compact_reasoning_window(&mut self) {
        let elapsed = self.turn.reasoning_elapsed();
        if self
            .transcript
            .collapse_compact_reasoning_to_receipt(elapsed)
        {
            self.turn.clear_reasoning_started();
        }
    }

    /// Record hidden tool-argument traffic as a provider update, and only
    /// render the safe file-mutation wording while the phased-live experiment
    /// is enabled. A partial call never reaches the execution bookkeeping.
    pub fn on_tool_call_preparing(&mut self, name: String, args_bytes: usize) {
        if self.turn.is_cancelling() {
            return;
        }
        self.close_compact_reasoning_window();
        // Hidden argument traffic is provider activity regardless of which
        // experiments are on: without this tick the state band declares
        // an idle wait mid-stream while a long tool call is arriving.
        // Only the rendered wording is gated.
        self.turn.note_model_update();
        self.turn.mark_busy();
        if toolview::is_file_mutation_tool(&name) {
            self.transcript.on_tool_call_preparing(
                ToolCallPreparation::FileMutation,
                name,
                args_bytes,
                self.turn.tick(),
            );
        }
    }

    /// Open a batch whenever it dispatched more than one call. Holding results
    /// preserves dispatch ordering and lets cemented turn rails be decided once
    /// the complete roster is known.
    pub fn on_tool_batch(&mut self, calls: &[ToolBatchCall]) {
        self.transcript.open_batch(calls);
        self.turn.mark_busy();
    }

    pub fn on_tool_started(&mut self, id: String, name: String, args: String) {
        self.close_compact_reasoning_window();
        self.note_call_children(&name, &args, "");
        self.transcript.on_tool_started(id, name, args);
        self.turn.mark_busy();
    }

    /// Resolve a dispatch by its engine id, retaining its original name and
    /// arguments even when concurrently dispatched calls settle out of order.
    ///
    /// `cancelling` is passed in rather than read: the transcript does not know
    /// about `BusyState`, it only needs to know whether to leave a cancellation
    /// spinner behind.
    pub fn on_tool_result(&mut self, id: &str, name: String, output: String, status: ToolStatus) {
        let task_report = (status == ToolStatus::Ok
            && toolview::KnownTool::parse(&name) == Some(toolview::KnownTool::UpdatePlan))
        .then(|| serde_json::from_str(&output))
        .transpose();
        let cancelling = self.turn.is_cancelling();
        // Before the result cements, and with the dispatched arguments the
        // transcript is about to resolve for itself: a cancellation names its
        // children in `ids` and its outcomes in the result, and a row joined
        // from only one of the two would name half of them.
        let args = self
            .transcript
            .running()
            .iter()
            .find(|tool| tool.id == id)
            .map_or_else(String::new, |tool| tool.args.clone());
        self.note_call_children(&name, &args, &output);
        self.transcript
            .on_tool_result(id, name, output, status, cancelling);
        match task_report {
            Ok(Some(report)) => self.accept_task_list(report),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, "successful update_plan returned an invalid report")
            }
        }
        self.settle_task_list_if_ready();
        self.turn.mark_busy();
    }

    pub fn on_prompt_turn_complete(&mut self) {
        self.context.finish_compaction();
        self.end_turn();
        self.settle_task_list_if_ready();
        self.turn.finish_turn();
        self.settle_approval_after_root_turn();
    }

    pub fn on_prompt_turn_cancelled(&mut self) {
        self.context.finish_compaction();
        self.end_turn();
        self.transcript
            .cement(LiveContent::Notice("Interrupted by user".to_string()));
        self.turn.finish_turn();
        self.settle_approval_after_root_turn();
    }

    /// A fault ends the turn, and is *cemented* rather than left live: the
    /// block tells the user to send a follow-up to resume, and the next
    /// submission replaces the live region — so a live fault block deletes
    /// itself the moment the user does the one thing it asks for. The budget
    /// block beside it cements too; two terminal events that disagree about
    /// whether they survive their own recovery is the inconsistency this pair
    /// exists to remove.
    pub fn on_error(&mut self, message: String) {
        self.cement_terminal(LiveContent::Error(message));
    }

    /// A notice ends the turn, so it clears the same in-flight state
    /// `on_prompt_turn_complete` does. A notice can now follow tool execution (a turn
    /// that ran tools and then closed on reasoning alone), so a call that was
    /// aborted without ever reporting a result would otherwise keep rendering
    /// as running under a turn that is over.
    pub fn on_notice(&mut self, message: String) {
        self.cement_terminal(LiveContent::Notice(message));
    }

    /// Deliberately not `cement_terminal`: a progress message belongs to a turn
    /// that is still running, so clearing the live region here would report the
    /// turn as over and hand the composer back mid-stream.
    pub fn on_progress(&mut self, message: String) {
        let Some(message) = visible_progress_message(&message) else {
            return;
        };
        let waiting_for_children = matches!(self.transcript.live(), LiveContent::WaitingChildren);
        self.settle_live_region();
        if waiting_for_children && self.turn.is_busy() && !self.turn.is_cancelling() {
            self.transcript.replace_live(LiveContent::WaitingChildren);
        }
        self.transcript.cement(LiveContent::Notice(message));
    }

    /// The one path every terminal turn-status event takes. Extracted so a
    /// variant that renders differently cannot also clear differently: what a
    /// turn ending normally clears is a routing decision, not a rendering one.
    fn cement_terminal(&mut self, content: LiveContent) {
        self.context.finish_compaction();
        self.settle_live_region();
        self.transcript.cement(content);
        self.transcript.end_turn_dispatch();
        self.turn.finish_turn();
        self.settle_approval_after_root_turn();
    }

    fn settle_approval_after_root_turn(&mut self) {
        if self
            .modals
            .approval()
            .is_some_and(|approval| approval.subagent_id().is_none())
        {
            self.modals.close_approval();
        }
        self.promote_child_approval();
    }
}

fn visible_progress_message(message: &str) -> Option<String> {
    let clauses = message
        .split(". ")
        .filter(|clause| !is_successful_completion_notice(clause))
        .collect::<Vec<_>>();
    let visible = clauses.join(". ");
    (!visible.trim().is_empty()).then_some(visible)
}

fn is_successful_completion_notice(clause: &str) -> bool {
    let clause = clause.strip_suffix('.').unwrap_or(clause);
    let Some(remainder) = clause.strip_prefix("Added ") else {
        return false;
    };
    let Some((count, detail)) = remainder.split_once(' ') else {
        return false;
    };
    if count.is_empty() || !count.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    matches!(
        detail,
        "spawned completion notice(s) to conversation history"
            | "detached completion notice(s) to conversation history"
    )
}
