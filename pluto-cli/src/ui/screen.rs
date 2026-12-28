//! `Screen` — the reducer's composition root for private UI state owners.
//!
//! Named for the type rather than "model", which in this crate already means an
//! LLM: `model_picker` chooses one, `Screen::model` holds the active id, and
//! `MODEL_SELECT_COMMAND` selects it. A file called `model.rs` whose `self.model`
//! referred to something else costs a beat on every read.
//!
//! Agent-event transitions and cross-owner workflows live in named child
//! modules. This file composes those owners and exposes the few borrowed views
//! needed by renderers and the reducer.

use std::time::Duration;

use pluto_engine::agent::SubagentOccupancySnapshot;

use crate::ui::modal::ModalStack;
use crate::ui::task_list::TaskListState;
use crate::ui::transcript::Transcript;

mod agent;
mod context;
pub(crate) mod subagents;

/// Test-only conveniences (`ScreenTestExt`): fixture adapters for injected
/// registries plus direct field accessors for setup that is impractical to
/// reach through a full interaction.
#[cfg(test)]
pub(crate) mod test_api;

pub(crate) mod composer;
mod input;
pub(crate) mod modal;
pub mod model_refresh;
pub(crate) mod selection;
mod session;
pub mod statusline;
pub(crate) mod token_meter;
mod transcript;
pub(crate) mod turn;

/// After this much silence, a rendered activity state must describe the lack
/// of a model update rather than keep animating as though work were observable.
/// This is presentation-only; the engine's independently configurable watchdog
/// decides when an actually stalled request becomes an error.
pub(crate) const MODEL_UPDATE_QUIET_AFTER: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    /// Cemented scrollback, the live region, and the bookkeeping that governs
    /// what may cross between them. See `ui::transcript`.
    transcript: Transcript,
    /// Token accounting for the status line — how full the model's context
    /// window is, the session's cumulative spend, and the ceiling it divides
    /// by. See `token_meter`.
    tokens: token_meter::TokenMeter,
    /// The request-sizing snapshot and live compaction indicator displayed by
    /// the context status segment and `/context`.
    context: context::ContextState,
    /// The composer: input buffer, recall history, pending steers, and the
    /// prompt block that gates submission. See `composer`.
    composer: composer::Composer,
    /// The active agent/model selection, their catalogs, the pending switch
    /// intents, and the queued deferred switch. See `selection`.
    selection: selection::Selection,
    pending_plan_handoff: Option<crate::ui::contract::PlanArtifact>,
    task_list: Option<TaskListState>,
    /// Whether this run resolves host-execution requirements automatically.
    /// It is display-only state; the engine owns the actual policy decision.
    auto_approve: bool,
    /// Catalog provenance: how fresh each provider is, what the last refresh
    /// changed, and whether it may run at all. See `model_refresh`.
    model_refresh: model_refresh::ModelRefresh,
    /// The durable session this runtime is bound to, anchored by the header.
    /// Empty before `start_session`. Used to mark the current row in the
    /// `/resume` picker and to omit the current session when listing resumes.
    session_id: String,
    /// Draw the session header with ASCII lettering. Set at bootstrap.
    ascii_glyphs: bool,
    /// Everything in front of the transcript, in one priority-ordered stack.
    ///
    /// Approval and overlay were separate `Option` fields with the precedence
    /// between them spelled out once in the renderer and again in the key
    /// router — in opposite orders. See `ui::modal`.
    modals: ModalStack,
    /// Status-line configuration, its editor draft, and the transcript/zen
    /// layout the line belongs to. See `statusline`.
    statusline: statusline::StatuslineState,
    turn: turn::TurnState,
    /// Child status, scoped transcripts, spend, and inspection selection.
    /// Child events never enter the root `on_event` transition above.
    subagents: subagents::SubagentUiState,
    /// Last admission snapshot copied from the runtime for status rendering.
    subagent_occupancy: SubagentOccupancySnapshot,
    /// Direct child action IDs stay unique across picker close/reopen cycles.
    subagent_action_request: crate::ui::contract::SubagentActionRequestId,
    background_active_count: usize,
}

pub(crate) const IMPLEMENTATION_HANDOFF_INSTRUCTION: &str = "Implement the approved plan from the preceding plan response. Use the available build tools, make the changes, and carry the work through verification.";

impl Default for Screen {
    fn default() -> Self {
        Self::new()
    }
}

impl Screen {
    pub(crate) fn composer(&self) -> &composer::Composer {
        &self.composer
    }

    pub(crate) fn composer_mut(&mut self) -> &mut composer::Composer {
        &mut self.composer
    }

    pub(crate) fn selection(&self) -> &selection::Selection {
        &self.selection
    }

    pub(crate) fn selection_mut(&mut self) -> &mut selection::Selection {
        &mut self.selection
    }

    pub(crate) fn statusline_state(&self) -> &statusline::StatuslineState {
        &self.statusline
    }

    pub(crate) fn statusline_state_mut(&mut self) -> &mut statusline::StatuslineState {
        &mut self.statusline
    }

    pub(crate) fn tokens(&self) -> &token_meter::TokenMeter {
        &self.tokens
    }

    pub(crate) fn tokens_mut(&mut self) -> &mut token_meter::TokenMeter {
        &mut self.tokens
    }

    pub(crate) fn context_state(&self) -> &context::ContextState {
        &self.context
    }

    pub(crate) fn subagent_occupancy(&self) -> SubagentOccupancySnapshot {
        self.subagent_occupancy
    }

    pub(crate) fn update_subagent_occupancy(
        &mut self,
        occupancy: SubagentOccupancySnapshot,
    ) -> bool {
        if self.subagent_occupancy == occupancy {
            return false;
        }
        self.subagent_occupancy = occupancy;
        true
    }

    pub(crate) fn next_subagent_action_request(
        &mut self,
    ) -> crate::ui::contract::SubagentActionRequestId {
        self.subagent_action_request = self.subagent_action_request.next();
        self.subagent_action_request
    }

    pub(crate) fn context_report(&self) -> String {
        self.context.report()
    }

    pub(crate) fn set_compaction_mode(&mut self, mode: pluto_engine::config::CompactionMode) {
        self.context.set_mode(mode);
    }

    pub(crate) fn invalidate_context_for_model_switch(&mut self, context_tokens: u32) {
        self.context.invalidate_for_model_switch();
        self.tokens.reset_context();
        self.tokens.set_context_limit(context_tokens);
    }

    pub(crate) fn turn(&self) -> &turn::TurnState {
        &self.turn
    }

    pub(crate) fn turn_mut(&mut self) -> &mut turn::TurnState {
        &mut self.turn
    }

    pub(crate) fn modals(&self) -> &ModalStack {
        &self.modals
    }

    pub(crate) fn modals_mut(&mut self) -> &mut ModalStack {
        &mut self.modals
    }

    pub(crate) fn model_refresh(&self) -> &model_refresh::ModelRefresh {
        &self.model_refresh
    }

    pub(crate) fn model_refresh_mut(&mut self) -> &mut model_refresh::ModelRefresh {
        &mut self.model_refresh
    }

    pub(crate) fn auto_approve(&self) -> bool {
        self.auto_approve
    }

    pub fn new() -> Self {
        Self {
            transcript: Transcript::default(),
            tokens: token_meter::TokenMeter::new(),
            context: context::ContextState::default(),
            composer: composer::Composer::new(),
            selection: selection::Selection::new(),
            pending_plan_handoff: None,
            task_list: None,
            auto_approve: false,
            model_refresh: model_refresh::ModelRefresh::new(),
            session_id: String::new(),
            ascii_glyphs: false,
            modals: ModalStack::default(),
            statusline: statusline::StatuslineState::new(),
            turn: turn::TurnState::new(),
            subagents: subagents::SubagentUiState::default(),
            subagent_occupancy: SubagentOccupancySnapshot::default(),
            subagent_action_request: crate::ui::contract::SubagentActionRequestId::default(),
            background_active_count: 0,
        }
    }
}

#[cfg(test)]
mod tests;
