//! Agent-event transitions for [`Screen`].
//!
//! Keeping these transitions separate from the composer and presentation state
//! makes the stream/tool lifecycle explicit without broadening `Screen`'s API.

use std::collections::{HashMap, HashSet};

use pluto_engine::agent::{
    AgentEvent, BudgetKind, BudgetUsage, BudgetWarning, ToolBatchCall, ToolStatus,
};

use crate::ui::plan::extract_plan_artifact;
use crate::ui::toolview::{GROUP_MIN, is_groupable};

use super::{
    ActivityCall, ActivityDetail, ActivityState, BusyState, LiveContent, LiveToolRow, RunningTool,
    Screen, SettledTool,
};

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
            self.transcript.cement_live();
            self.transcript.live = LiveContent::Spinner {
                label: "Cancelling".to_string(),
            };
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

    /// The in-flight tool rows, in dispatch order, collapsed by the same rule
    /// the batch flush uses.
    pub(crate) fn live_tool_rows(&self) -> Vec<LiveToolRow> {
        let mut calls: Vec<(u64, &str, &str)> = self
            .transcript
            .running
            .iter()
            .map(|tool| (tool.seq, tool.name.as_str(), tool.args.as_str()))
            .chain(
                self.transcript
                    .settled
                    .iter()
                    .map(|tool| (tool.seq, tool.name.as_str(), tool.args.as_str())),
            )
            .collect();
        calls.sort_by_key(|&(seq, _, _)| seq);

        let mut counts: HashMap<&str, usize> = HashMap::new();
        for &(_, name, _) in &calls {
            if is_groupable(name) {
                *counts.entry(name).or_default() += 1;
            }
        }

        let mut rows = Vec::new();
        let mut emitted: HashSet<&str> = HashSet::new();
        for &(_, name, args) in &calls {
            let count = counts.get(name).copied().unwrap_or(0);
            if count < GROUP_MIN {
                rows.push(LiveToolRow::Individual {
                    name: name.to_string(),
                    args: args.to_string(),
                });
            } else if emitted.insert(name) {
                rows.push(LiveToolRow::Group {
                    name: name.to_string(),
                    count,
                });
            }
        }
        rows
    }

    pub fn on_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextChunk(chunk) => self.on_text_chunk(chunk),
            AgentEvent::ReasoningChunk(chunk) => self.on_reasoning_chunk(chunk),
            AgentEvent::ApprovalRequested { request_id, calls } => {
                if self.transcript.activity_detail == ActivityDetail::Verbose {
                    self.transcript.cement_live();
                    self.transcript.live = LiveContent::Empty;
                } else if !matches!(self.transcript.live, LiveContent::Activity(_)) {
                    // Overwriting the live region here discarded whatever it
                    // held — a partial answer streamed just before the approval
                    // landed vanished without ever reaching scrollback.
                    self.transcript.cement_live();
                    self.transcript.live = LiveContent::Activity(ActivityState::new());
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

    /// Surface a rejected model switch without completing an in-flight turn.
    /// `on_notice` is for terminal turn notices and intentionally returns the
    /// screen to idle; a model-switch acknowledgement can arrive while the
    /// current turn is still streaming, so its notice is cemented alongside
    /// the existing live region instead.
    pub fn on_model_switch_rejected(&mut self, message: String) {
        self.transcript.cement(LiveContent::Notice(message));
    }

    pub fn on_text_chunk(&mut self, chunk: String) {
        if self.transcript.activity_detail == ActivityDetail::Compact && !chunk.trim().is_empty() {
            match &mut self.transcript.live {
                LiveContent::Markdown(text) => text.push_str(&chunk),
                _ => {
                    self.transcript.cement_live();
                    self.transcript.live = LiveContent::Markdown(chunk);
                }
            }
            self.mark_busy();
            return;
        }
        match &mut self.transcript.live {
            LiveContent::Markdown(text) => text.push_str(&chunk),
            _ if chunk.trim().is_empty() => {}
            _ => {
                self.transcript.cement_live();
                self.transcript.live = LiveContent::Markdown(chunk);
            }
        }
        self.mark_busy();
    }

    pub fn on_reasoning_chunk(&mut self, chunk: String) {
        if self.transcript.activity_detail == ActivityDetail::Compact {
            match &mut self.transcript.live {
                LiveContent::Activity(activity) => activity.push_reasoning(&chunk),
                _ => {
                    self.transcript.cement_live();
                    let mut activity = ActivityState::new();
                    activity.push_reasoning(&chunk);
                    self.transcript.live = LiveContent::Activity(activity);
                }
            }
            self.mark_busy();
            return;
        }
        match &mut self.transcript.live {
            LiveContent::Reasoning(reasoning) => reasoning.push_str(&chunk),
            _ => {
                self.transcript.cement_live();
                self.transcript.live = LiveContent::Reasoning(super::ReasoningState::new(chunk));
            }
        }
        self.mark_busy();
    }

    /// Open a batch whenever it dispatched more than one call. Holding results
    /// preserves dispatch ordering and lets cemented turn rails be decided once
    /// the complete roster is known.
    pub fn on_tool_batch(&mut self, calls: &[ToolBatchCall]) {
        self.transcript.batch =
            (calls.len() > 1).then(|| calls.iter().map(|call| call.id.clone()).collect());
        self.mark_busy();
    }

    pub fn on_tool_started(&mut self, id: String, name: String, args: String) {
        if self.transcript.activity_detail == ActivityDetail::Compact {
            if !matches!(self.transcript.live, LiveContent::Activity(_)) {
                self.transcript.cement_live();
                self.transcript.live = LiveContent::Activity(ActivityState::new());
            }
            if let LiveContent::Activity(activity) = &mut self.transcript.live {
                activity.calls.push(ActivityCall {
                    id: id.clone(),
                    name: name.clone(),
                    args: args.clone(),
                    output: String::new(),
                    status: None,
                    workspace_root: self.workspace_root.clone(),
                });
                self.transcript.railed.insert(id.clone());
            }
        } else {
            self.transcript.cement_live();
            self.transcript.live = LiveContent::Empty;
        }
        let seq = self.transcript.next_tool_seq;
        self.transcript.next_tool_seq += 1;
        self.transcript.running.push(RunningTool {
            id,
            name,
            args,
            seq,
        });
        self.mark_busy();
    }

    /// Resolve a dispatch by its engine id, retaining its original name and
    /// arguments even when concurrently dispatched calls settle out of order.
    pub fn on_tool_result(&mut self, id: &str, name: String, output: String, status: ToolStatus) {
        let cancelling = matches!(self.busy, BusyState::Cancelling);
        let dispatched = self
            .transcript
            .running
            .iter()
            .position(|tool| tool.id == id)
            .map(|index| self.transcript.running.remove(index));
        if self.transcript.activity_detail == ActivityDetail::Compact {
            let (resolved_name, args) = dispatched
                .as_ref()
                .map(|tool| (tool.name.clone(), tool.args.clone()))
                .unwrap_or((name.clone(), String::new()));
            // Resolved as an index rather than a `&mut` row: the miss arms need
            // to reassign `self.transcript.live`, which a borrow held across the match
            // would forbid.
            let live_row = match &self.transcript.live {
                LiveContent::Activity(activity) => {
                    activity.calls.iter().position(|call| call.id == id)
                }
                _ => None,
            };
            match live_row {
                Some(index) => {
                    if let LiveContent::Activity(activity) = &mut self.transcript.live {
                        let call = &mut activity.calls[index];
                        call.output = output.clone();
                        call.status = Some(status);
                    }
                }
                // The row exists, but in a receipt that is already in terminal
                // scrollback and cannot be revised. Re-creating it in a fresh
                // rail is what made the same call render two and three times,
                // so the update is dropped instead — loudly, because the user
                // is left looking at an unresolved `•` row.
                None if self.transcript.railed.contains(id) => {
                    tracing::warn!(
                        tool_id = id,
                        tool = %resolved_name,
                        "tool result arrived after its rail row was cemented; row stays unresolved"
                    );
                }
                None => {
                    if !matches!(self.transcript.live, LiveContent::Activity(_)) {
                        self.transcript.live = LiveContent::Activity(ActivityState::new());
                    }
                    if let LiveContent::Activity(activity) = &mut self.transcript.live {
                        activity.calls.push(ActivityCall {
                            id: id.to_string(),
                            name: resolved_name.clone(),
                            args: args.clone(),
                            output: output.clone(),
                            status: Some(status),
                            workspace_root: self.workspace_root.clone(),
                        });
                        self.transcript.railed.insert(id.to_string());
                    }
                }
            }
            // Mutations and failures are never cemented on *arrival*: doing so
            // put them above the live rail that was still counting them, so the
            // same call rendered twice and out of order. The batch boundary is
            // the earliest point at which that cannot happen, because no call
            // dispatched alongside them is still in flight.
            self.transcript.close_activity_segment_if_settled();
            if cancelling {
                // Keep the compact chronology alive until cancellation is
                // confirmed; the final receipt gets the cancellation marker.
                self.mark_busy();
            }
            self.mark_busy();
            return;
        }
        if self
            .transcript
            .batch
            .as_ref()
            .is_some_and(|roster| roster.contains(id))
        {
            let (seq, name, args, groupable) = match dispatched {
                Some(tool) => (tool.seq, tool.name, tool.args, true),
                None => (u64::MAX, name, String::new(), false),
            };
            self.transcript.settled.push(SettledTool {
                seq,
                name,
                args,
                output,
                status,
                groupable,
            });
            if self
                .transcript
                .batch
                .as_ref()
                .is_some_and(|roster| roster.len() == self.transcript.settled.len())
            {
                self.transcript.flush_batch();
            }
            if cancelling {
                self.transcript.live = LiveContent::Spinner {
                    label: "Cancelling".to_string(),
                };
            }
            self.mark_busy();
            return;
        }
        let (name, args) = match dispatched {
            Some(tool) => (tool.name, tool.args),
            None => (name, String::new()),
        };
        self.transcript.cement_live();
        self.transcript.cement(LiveContent::ToolComplete {
            name,
            args,
            output,
            status,
        });
        self.transcript.settle_live();
        if cancelling {
            self.transcript.live = LiveContent::Spinner {
                label: "Cancelling".to_string(),
            };
        }
        self.mark_busy();
    }

    pub fn on_prompt_turn_complete(&mut self) {
        self.transcript.flush_batch();
        self.transcript.cement_live();
        self.transcript.end_turn_dispatch();
        self.transcript.live = LiveContent::Empty;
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
        if let Some(artifact) = extract_plan_artifact(&response) {
            self.open_plan_handoff(artifact);
        }
    }

    pub fn on_prompt_turn_cancelled(&mut self) {
        self.transcript.flush_batch();
        self.transcript.cement_live();
        self.transcript.end_turn_dispatch();
        self.transcript.live = LiveContent::Empty;
        self.transcript
            .cement(LiveContent::Notice("Interrupted by user".to_string()));
        self.busy = BusyState::Idle;
        self.modals.close_approval();
    }

    pub fn on_error(&mut self, message: String) {
        self.transcript.flush_batch();
        self.transcript.cement_live();
        self.transcript.live = LiveContent::Error(message);
        self.busy = BusyState::Idle;
        self.modals.close_approval();
    }

    /// A notice ends the turn, so it clears the same in-flight state
    /// `on_prompt_turn_complete` does. A notice can now follow tool execution (a turn
    /// that ran tools and then closed on reasoning alone), so a call that was
    /// aborted without ever reporting a result would otherwise keep rendering
    /// as running under a turn that is over.
    pub fn on_notice(&mut self, message: String) {
        self.transcript.flush_batch();
        self.transcript.cement_live();
        self.transcript.cement(LiveContent::Notice(message));
        self.transcript.end_turn_dispatch();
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
        self.on_notice(budget_exhausted_message(kind, limit, usage));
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
            format_seconds(limit),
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

/// Whole units only. A budget is configured in round numbers and read at a
/// glance; "4h" is what the user set, and "4h 0m 0s" just costs them a second.
fn format_seconds(seconds: u64) -> String {
    match (seconds / 3_600, (seconds % 3_600) / 60, seconds % 60) {
        (0, 0, secs) => format!("{secs}s"),
        (0, mins, 0) => format!("{mins}m"),
        (0, mins, secs) => format!("{mins}m {secs}s"),
        (hours, 0, 0) => format!("{hours}h"),
        (hours, mins, _) => format!("{hours}h {mins}m"),
    }
}
