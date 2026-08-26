//! Agent-event transitions for [`Screen`].
//!
//! Keeping these transitions separate from the composer and presentation state
//! makes the stream/tool lifecycle explicit without broadening `Screen`'s API.

use pluto_engine::agent::{
    AgentEvent, BudgetKind, BudgetUsage, BudgetWarning, ToolBatchCall, ToolStatus,
};

use crate::ui::contract::format_whole_seconds;
use crate::ui::plan::{PlanExtractError, extract_plan_artifact};
use crate::ui::toolview;

use super::{ActivityDetail, ActivityState, BusyState, LiveContent, Screen, ToolCallPreparation};

impl Screen {
    /// Immediate cancel: preserve whatever the turn already produced, record
    /// the interruption, and go straight to `Idle`. Used by the mock/fixture bridge (`UiCommand::Cancel`),
    /// which reconciles a driver that has already cancelled its (synthetic,
    /// single-threaded) runner — there is no live background task racing this
    /// call, so there is nothing to wait for.
    pub fn cancel(&mut self) {
        self.on_prompt_turn_cancelled();
    }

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
        self.busy = BusyState::Cancelling;
    }

    /// Report activity from the live turn (`Busy`), without downgrading a
    /// `Cancelling` composer back to plain `Busy`. Once Escape has been
    /// pressed, the old task's stray in-flight events (a text chunk already
    /// queued before the cancellation token landed, a tool result racing the
    /// abort) must not make the composer look re-armed — only
    /// `AgentEvent::PromptTurnCancelled` (via `on_prompt_turn_complete`) may clear
    /// `Cancelling`.
    fn mark_busy(&mut self) {
        if !matches!(self.busy, BusyState::Cancelling) {
            self.busy = BusyState::Busy;
        }
    }

    pub fn on_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextChunk(chunk) => self.on_text_chunk(chunk),
            AgentEvent::ReasoningChunk(chunk) => self.on_reasoning_chunk(chunk),
            AgentEvent::ToolCallPreparing { name } => self.on_tool_call_preparing(name),
            AgentEvent::ApprovalRequested { request_id, calls } => {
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
                self.modals
                    .set_approval(super::ApprovalState::new(request_id, calls));
            }
            AgentEvent::ToolBatch { calls } => self.on_tool_batch(&calls),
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
            } => self.on_usage(input_tokens, output_tokens),
            AgentEvent::PromptTurnComplete { response } => {
                self.on_prompt_turn_complete_with_response(response)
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
            AgentEvent::BudgetExhausted { kind, limit, usage } => {
                self.on_budget_exhausted(kind, limit, &usage)
            }
            AgentEvent::BudgetWarning(warning) => self.on_budget_warning(warning),
            AgentEvent::Error(message) => self.on_error(message),
            AgentEvent::Notice(message) => self.on_notice(message),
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
        if has_text && self.experiments.phased_llm_live() {
            let elapsed = self.reasoning_elapsed();
            if self.transcript.collapse_reasoning_to_receipt(elapsed) {
                self.reasoning_started_tick = None;
            }
        }
        self.transcript.push_text(chunk);
        if has_text {
            self.reasoning_started_tick = None;
            self.model_updated_tick = Some(self.tick);
        }
        self.mark_busy();
    }

    pub fn on_reasoning_chunk(&mut self, chunk: String) {
        let has_reasoning = !chunk.trim().is_empty();
        let opened_reasoning = self.transcript.push_reasoning(chunk);
        if opened_reasoning || (has_reasoning && self.reasoning_started_tick.is_none()) {
            self.reasoning_started_tick = Some(self.tick);
        }
        if has_reasoning {
            self.model_updated_tick = Some(self.tick);
        }
        self.mark_busy();
    }

    /// Record hidden tool-argument traffic as a provider update, and only
    /// render the safe file-mutation wording while the phased-live experiment
    /// is enabled. A partial call never reaches the execution bookkeeping.
    pub fn on_tool_call_preparing(&mut self, name: String) {
        if matches!(self.busy, BusyState::Cancelling) {
            return;
        }
        // Hidden argument traffic is provider activity regardless of which
        // experiments are on: without this tick the state band declares
        // "Still thinking" mid-stream while a long tool call is arriving.
        // Only the rendered wording is gated.
        self.model_updated_tick = Some(self.tick);
        self.mark_busy();
        if !self.experiments.phased_llm_live() {
            return;
        }
        if toolview::is_file_mutation_tool(&name) {
            self.transcript
                .on_tool_call_preparing(ToolCallPreparation::FileMutation);
        }
    }

    /// Open a batch whenever it dispatched more than one call. Holding results
    /// preserves dispatch ordering and lets cemented turn rails be decided once
    /// the complete roster is known.
    pub fn on_tool_batch(&mut self, calls: &[ToolBatchCall]) {
        self.transcript.open_batch(calls);
        self.mark_busy();
    }

    pub fn on_tool_started(&mut self, id: String, name: String, args: String) {
        self.transcript.on_tool_started(id, name, args);
        self.mark_busy();
    }

    /// Resolve a dispatch by its engine id, retaining its original name and
    /// arguments even when concurrently dispatched calls settle out of order.
    ///
    /// `cancelling` is passed in rather than read: the transcript does not know
    /// about `BusyState`, it only needs to know whether to leave a cancellation
    /// spinner behind.
    pub fn on_tool_result(&mut self, id: &str, name: String, output: String, status: ToolStatus) {
        let cancelling = matches!(self.busy, BusyState::Cancelling);
        self.transcript
            .on_tool_result(id, name, output, status, cancelling);
        self.mark_busy();
    }

    pub fn on_model_switch_rejected(&mut self, message: String) {
        self.transcript.cement(LiveContent::Notice(message));
    }

    pub fn on_prompt_turn_complete(&mut self) {
        self.transcript.end_turn();
        self.reasoning_started_tick = None;
        self.model_updated_tick = None;
        self.busy = BusyState::Idle;
        self.modals.close_approval();
    }

    fn on_prompt_turn_complete_with_response(&mut self, response: String) {
        self.on_prompt_turn_complete();
        if self.agent != "plan" {
            return;
        }
        // The plan agent is also a conversational agent. Only a response that
        // explicitly contains a valid final artifact opens the handoff; an
        // ordinary discussion response has already been rendered and should
        // end like any other completed turn.
        match extract_plan_artifact(&response) {
            Ok(artifact) => self.open_plan_handoff(artifact),
            // An ordinary discussion response has already been rendered and
            // ends like any other completed turn.
            Err(PlanExtractError::NoPlanSection) => {}
            // The model ended on a plan and the artifact was rejected. Say so:
            // silence here looks exactly like a handoff modal that failed to
            // open, and the reason is only recoverable from the session store.
            Err(error) => self
                .transcript
                .cement(LiveContent::Notice(format!(
                    "Plan handoff unavailable: {error}. Ask for the plan again as a final \"## Implementation Plan\" section."
                ))),
        }
    }

    pub fn on_prompt_turn_cancelled(&mut self) {
        self.transcript.end_turn();
        self.transcript
            .cement(LiveContent::Notice("Interrupted by user".to_string()));
        self.reasoning_started_tick = None;
        self.model_updated_tick = None;
        self.busy = BusyState::Idle;
        self.modals.close_approval();
    }

    /// A fault ends the turn. Under `terminal-blocks` it is *cemented* rather
    /// than left live: the block tells the user to send a follow-up to resume,
    /// and the next submission replaces the live region — so a live fault block
    /// deletes itself the moment the user does the one thing it asks for. The
    /// budget block beside it already cements, and two terminal events that
    /// disagree about whether they survive their own recovery is the
    /// inconsistency this pair exists to remove.
    ///
    /// The off path keeps the live `Error` exactly as it shipped.
    pub fn on_error(&mut self, message: String) {
        if self.experiments.terminal_blocks() {
            self.cement_terminal(LiveContent::Error(message));
            return;
        }
        self.transcript.settle_and_cement();
        self.transcript.replace_live(LiveContent::Error(message));
        self.reasoning_started_tick = None;
        self.model_updated_tick = None;
        self.busy = BusyState::Idle;
        self.modals.close_approval();
    }

    /// A notice ends the turn, so it clears the same in-flight state
    /// `on_prompt_turn_complete` does. A notice can now follow tool execution (a turn
    /// that ran tools and then closed on reasoning alone), so a call that was
    /// aborted without ever reporting a result would otherwise keep rendering
    /// as running under a turn that is over.
    pub fn on_notice(&mut self, message: String) {
        self.cement_terminal(LiveContent::Notice(message));
    }

    /// The one path every terminal turn-status event takes. Extracted so a
    /// variant that renders differently cannot also clear differently: what a
    /// turn ending normally clears is a routing decision, not a rendering one.
    fn cement_terminal(&mut self, content: LiveContent) {
        self.transcript.settle_and_cement();
        self.transcript.cement(content);
        self.transcript.end_turn_dispatch();
        self.reasoning_started_tick = None;
        self.model_updated_tick = None;
        self.busy = BusyState::Idle;
        self.modals.close_approval();
    }

    /// The prompt turn used up a budget dimension and stopped.
    ///
    /// Rendered as a notice, not an error: nothing failed, and colouring it red
    /// would tell the user to go looking for a problem that does not exist.
    /// Routed through `on_notice` so it clears exactly the in-flight state a
    /// turn ending normally clears — a tool row left rendering as running under
    /// a stopped prompt turn is the failure mode this shares with every other
    /// terminal event.
    pub fn on_budget_exhausted(&mut self, kind: BudgetKind, limit: u64, usage: &BudgetUsage) {
        // The experiment changes the rendering, never the routing: both arms
        // go through `cement_terminal`, so an aborted tool call cannot keep
        // rendering as running under a stopped turn on either path.
        let content = if self.experiments.terminal_blocks() {
            LiveContent::BudgetExhausted {
                kind,
                limit,
                usage: *usage,
            }
        } else {
            LiveContent::Notice(budget_exhausted_message(kind, limit, usage))
        };
        self.cement_terminal(content);
    }

    /// Nonterminal, so it deliberately does *not* go through `on_notice`: the
    /// prompt turn is still running, and clearing busy state here would leave the
    /// composer editable while the engine is still working.
    pub fn on_budget_warning(&mut self, warning: BudgetWarning) {
        self.transcript
            .cement(LiveContent::Notice(warning.message().to_string()));
    }

    pub fn on_usage(&mut self, input_tokens: u32, output_tokens: u32) {
        self.context_tokens = input_tokens;
        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(output_tokens);
    }
}

/// What the user is told when a prompt turn runs out of budget.
///
/// Every dimension reports the limit that was hit *and* what was spent, because
/// the two together are what make the message actionable. For model requests the
/// calls-per-model-request ratio is the actionable part: a run that batched well
/// and still ran out needs a larger limit, while one that spent a model request
/// per call ran out because it serialized independent work, and raising the
/// limit would only buy more of the same.
fn budget_exhausted_message(kind: BudgetKind, limit: u64, usage: &BudgetUsage) -> String {
    let detail = match kind {
        BudgetKind::ModelRequests => format!(
            "reached its limit of {limit} model requests after {} tool calls ({:.1} per model request)",
            usage.tool_calls,
            usage.calls_per_model_request()
        ),
        BudgetKind::ActiveTime => format!(
            "reached its active-time limit of {} after {} model requests and {} tool calls",
            format_whole_seconds(limit),
            usage.model_requests,
            usage.tool_calls
        ),
        BudgetKind::TotalTokens => format!(
            "reached its limit of {limit} tokens after {} model requests ({} in, {} out)",
            usage.model_requests, usage.reported_input_tokens, usage.reported_output_tokens
        ),
    };
    format!("Stopped: this request {detail}. Send a follow-up message to continue.")
}
