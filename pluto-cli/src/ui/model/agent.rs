//! Agent-event transitions for [`Screen`].
//!
//! Keeping these transitions separate from the composer and presentation state
//! makes the stream/tool lifecycle explicit without broadening `Screen`'s API.

use std::collections::{HashMap, HashSet};

use pluto_engine::agent::{
    AgentEvent, BudgetKind, BudgetUsage, BudgetWarning, ToolBatchCall, ToolStatus,
};

use crate::ui::toolview::{GROUP_MIN, is_groupable};

use super::{
    ActivityCall, ActivityDetail, ActivityState, BusyState, LiveContent, LiveToolRow, Rail,
    RunningTool, Screen, SettledTool, ToolGroupMember,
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
        // The spinner replaces the live region. Cement first so an interrupted
        // answer or thought remains readable instead of disappearing at the
        // exact moment the user asks the agent to stop.
        self.cement_live();
        self.live = LiveContent::Spinner {
            label: "Cancelling".to_string(),
        };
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

    /// Whether a batch is holding resolved calls that have not cemented yet.
    pub(crate) fn has_held_results(&self) -> bool {
        !self.settled.is_empty()
    }

    /// The in-flight tool rows, in dispatch order, collapsed by the same rule
    /// the batch flush uses.
    pub(crate) fn live_tool_rows(&self) -> Vec<LiveToolRow> {
        let mut calls: Vec<(u64, &str, &str)> = self
            .running
            .iter()
            .map(|tool| (tool.seq, tool.name.as_str(), tool.args.as_str()))
            .chain(
                self.settled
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
                if self.activity_detail == ActivityDetail::Verbose {
                    self.cement_live();
                    self.live = LiveContent::Empty;
                } else if !matches!(self.live, LiveContent::Activity(_)) {
                    self.live = LiveContent::Activity(ActivityState::new());
                }
                self.approval = Some(super::ApprovalState::new(request_id, calls));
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
            AgentEvent::PromptTurnComplete => self.on_prompt_turn_complete(),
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
        self.cement(LiveContent::Notice(message));
    }

    pub fn on_text_chunk(&mut self, chunk: String) {
        if self.activity_detail == ActivityDetail::Compact && !chunk.trim().is_empty() {
            match &mut self.live {
                LiveContent::Markdown(text) => text.push_str(&chunk),
                _ => {
                    self.cement_live();
                    self.live = LiveContent::Markdown(chunk);
                }
            }
            self.mark_busy();
            return;
        }
        match &mut self.live {
            LiveContent::Markdown(text) => text.push_str(&chunk),
            _ if chunk.trim().is_empty() => {}
            _ => {
                self.cement_live();
                self.live = LiveContent::Markdown(chunk);
            }
        }
        self.mark_busy();
    }

    pub fn on_reasoning_chunk(&mut self, chunk: String) {
        if self.activity_detail == ActivityDetail::Compact {
            match &mut self.live {
                LiveContent::Activity(activity) => activity.push_reasoning(&chunk),
                _ => {
                    self.cement_live();
                    let mut activity = ActivityState::new();
                    activity.push_reasoning(&chunk);
                    self.live = LiveContent::Activity(activity);
                }
            }
            self.mark_busy();
            return;
        }
        match &mut self.live {
            LiveContent::Reasoning(reasoning) => reasoning.push_str(&chunk),
            _ => {
                self.cement_live();
                self.live = LiveContent::Reasoning(super::ReasoningState::new(chunk));
            }
        }
        self.mark_busy();
    }

    /// Open a batch whenever it dispatched more than one call. Holding results
    /// preserves dispatch ordering and lets cemented turn rails be decided once
    /// the complete roster is known.
    pub fn on_tool_batch(&mut self, calls: &[ToolBatchCall]) {
        self.batch = (calls.len() > 1).then(|| calls.iter().map(|call| call.id.clone()).collect());
        self.mark_busy();
    }

    pub fn on_tool_started(&mut self, id: String, name: String, args: String) {
        if self.activity_detail == ActivityDetail::Compact {
            if !matches!(self.live, LiveContent::Activity(_)) {
                self.cement_live();
                self.live = LiveContent::Activity(ActivityState::new());
            }
            if let LiveContent::Activity(activity) = &mut self.live {
                activity.calls.push(ActivityCall {
                    id: id.clone(),
                    name: name.clone(),
                    args: args.clone(),
                    output: String::new(),
                    status: None,
                    workspace_root: self.workspace_root.clone(),
                });
            }
        } else {
            self.cement_live();
            self.live = LiveContent::Empty;
        }
        let seq = self.next_tool_seq;
        self.next_tool_seq += 1;
        self.running.push(RunningTool {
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
            .running
            .iter()
            .position(|tool| tool.id == id)
            .map(|index| self.running.remove(index));
        if self.activity_detail == ActivityDetail::Compact {
            let (resolved_name, args) = dispatched
                .as_ref()
                .map(|tool| (tool.name.clone(), tool.args.clone()))
                .unwrap_or((name.clone(), String::new()));
            if !matches!(self.live, LiveContent::Activity(_)) {
                self.live = LiveContent::Activity(ActivityState::new());
            }
            if let LiveContent::Activity(activity) = &mut self.live {
                if let Some(call) = activity.calls.iter_mut().find(|call| call.id == id) {
                    call.output = output.clone();
                    call.status = Some(status);
                } else {
                    activity.calls.push(ActivityCall {
                        id: id.to_string(),
                        name: resolved_name.clone(),
                        args: args.clone(),
                        output: output.clone(),
                        status: Some(status),
                        workspace_root: self.workspace_root.clone(),
                    });
                }
            }
            // Mutations and failures stay individually visible, but they are
            // *not* cemented here. Cementing on arrival put them above the live
            // rail that was still counting them, so the same call rendered
            // twice and out of order. The receipt derives them from its own
            // calls when the segment settles, which also gives a restored
            // session the promoted rows it never used to emit.
            if cancelling {
                // Keep the compact chronology alive until cancellation is
                // confirmed; the final receipt gets the cancellation marker.
                self.mark_busy();
            }
            self.mark_busy();
            return;
        }
        if self
            .batch
            .as_ref()
            .is_some_and(|roster| roster.contains(id))
        {
            let (seq, name, args, groupable) = match dispatched {
                Some(tool) => (tool.seq, tool.name, tool.args, true),
                None => (u64::MAX, name, String::new(), false),
            };
            self.settled.push(SettledTool {
                seq,
                name,
                args,
                output,
                status,
                groupable,
            });
            if self
                .batch
                .as_ref()
                .is_some_and(|roster| roster.len() == self.settled.len())
            {
                self.flush_batch();
            }
            if cancelling {
                self.live = LiveContent::Spinner {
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
        self.cement_live();
        self.cement(LiveContent::ToolComplete {
            name,
            args,
            output,
            status,
        });
        self.settle_live();
        if cancelling {
            self.live = LiveContent::Spinner {
                label: "Cancelling".to_string(),
            };
        }
        self.mark_busy();
    }

    /// Cement a held batch in dispatch order, grouping successful compatible
    /// calls and adding a rail only when multiple blocks remain.
    pub(super) fn flush_batch(&mut self) {
        if self.activity_detail == ActivityDetail::Compact {
            self.batch = None;
            self.settled.clear();
            return;
        }
        self.batch = None;
        if self.settled.is_empty() {
            return;
        }
        let mut settled = std::mem::take(&mut self.settled);
        settled.sort_by_key(|tool| tool.seq);
        self.cement_live();

        let mut counts: HashMap<&str, usize> = HashMap::new();
        for tool in &settled {
            if tool.groupable && tool.status == ToolStatus::Ok {
                *counts.entry(tool.name.as_str()).or_default() += 1;
            }
        }
        let collapsed: HashSet<&str> = counts
            .iter()
            .filter(|&(_, &count)| count >= GROUP_MIN)
            .map(|(&name, _)| name)
            .collect();

        let mut blocks = Vec::new();
        let mut emitted: HashSet<&str> = HashSet::new();
        for tool in &settled {
            let joins_group = tool.groupable
                && tool.status == ToolStatus::Ok
                && collapsed.contains(tool.name.as_str());
            if !joins_group {
                blocks.push(LiveContent::ToolComplete {
                    name: tool.name.clone(),
                    args: tool.args.clone(),
                    output: tool.output.clone(),
                    status: tool.status,
                });
            } else if emitted.insert(tool.name.as_str()) {
                blocks.push(LiveContent::ToolGroup {
                    name: tool.name.clone(),
                    members: settled
                        .iter()
                        .filter(|member| {
                            member.name == tool.name
                                && member.groupable
                                && member.status == ToolStatus::Ok
                        })
                        .map(|member| ToolGroupMember {
                            args: member.args.clone(),
                            output: member.output.clone(),
                        })
                        .collect(),
                });
            }
        }
        let last = blocks.len().saturating_sub(1);
        let railed = blocks.len() > 1;
        for (index, block) in blocks.into_iter().enumerate() {
            let rail = railed.then_some(match index {
                0 => Rail::Opening {
                    calls: settled.len(),
                },
                index if index == last => Rail::Closing,
                _ => Rail::Inside,
            });
            self.cement_railed(block, rail);
        }
        self.settle_live();
    }

    fn settle_live(&mut self) {
        if self.activity_detail == ActivityDetail::Compact {
            return;
        }
        self.live = if self.running.is_empty() && self.settled.is_empty() {
            LiveContent::Spinner {
                label: "Thinking".to_string(),
            }
        } else {
            LiveContent::Empty
        };
    }

    pub fn on_prompt_turn_complete(&mut self) {
        self.flush_batch();
        self.cement_live();
        self.running.clear();
        self.live = LiveContent::Empty;
        self.busy = BusyState::Idle;
        self.approval = None;
    }

    pub fn on_prompt_turn_cancelled(&mut self) {
        self.flush_batch();
        self.cement_live();
        self.running.clear();
        self.live = LiveContent::Empty;
        self.cement(LiveContent::Notice("Interrupted by user".to_string()));
        self.busy = BusyState::Idle;
        self.approval = None;
    }

    pub fn on_error(&mut self, message: String) {
        self.flush_batch();
        self.cement_live();
        self.live = LiveContent::Error(message);
        self.busy = BusyState::Idle;
        self.approval = None;
    }

    /// A notice ends the turn, so it clears the same in-flight state
    /// `on_prompt_turn_complete` does. A notice can now follow tool execution (a turn
    /// that ran tools and then closed on reasoning alone), so a call that was
    /// aborted without ever reporting a result would otherwise keep rendering
    /// as running under a turn that is over.
    pub fn on_notice(&mut self, message: String) {
        self.flush_batch();
        self.cement_live();
        self.cement(LiveContent::Notice(message));
        self.running.clear();
        self.busy = BusyState::Idle;
        self.approval = None;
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
        self.cement(LiveContent::Notice(warning.message().to_string()));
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
