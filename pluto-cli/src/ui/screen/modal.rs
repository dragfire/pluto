//! Modal opening, precedence, and effects that cross owner boundaries.

use crate::ui::agent_picker::AgentPickerState;
use crate::ui::child_session::{ChildSessionBody, ChildSessionState};
use crate::ui::contract::{Key, PlanHandoffChoice, SessionLaunch, UiEffect};
use crate::ui::overlay::{OverlayAction, OverlayState};
use crate::ui::permissions_picker::{GrantChoice, PermissionsPickerState};
use crate::ui::plan::PlanHandoffState;
use crate::ui::provider_setup::ProviderSetupState;
use crate::ui::session_picker::{SessionChoice, SessionPickerState};
use crate::ui::transcript::LiveContent;

use super::selection::{AgentSwitchIntent, ModelSwitchIntent};
use super::{IMPLEMENTATION_HANDOFF_INSTRUCTION, Screen};

impl Screen {
    /// Open the full session view on the selected child. The composer keeps
    /// its text so a half-typed steer survives a look at the child.
    pub(crate) fn open_child_session(&mut self) -> Option<UiEffect> {
        let id = self.subagents.selected()?.clone();
        self.modals
            .set_overlay(OverlayState::child_session(ChildSessionState::new()));
        self.request_subagent_transcript(&id)
    }

    /// A reload replaces every item, so a scrolled view keeps its distance
    /// from the newest output instead of an item that no longer exists.
    pub(crate) fn rebase_child_session_after_reload(&mut self) {
        if let Some(view) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::child_session_mut)
        {
            view.keep_distance_from_newest();
        }
    }

    pub(crate) fn observe_child_session_body(&mut self, body: ChildSessionBody) {
        if let Some(view) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::child_session_mut)
        {
            view.observe_body(body);
        }
    }

    /// Switch the open child session view. The selection wraps rather than
    /// clearing, so the view always has a child to show.
    fn cycle_child_session(&mut self, forward: bool) -> Option<UiEffect> {
        let id = self
            .subagents
            .cycle_selection(forward)
            .or_else(|| self.subagents.cycle_selection(forward))?;
        if let Some(view) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::child_session_mut)
        {
            view.follow_newest();
        }
        self.request_subagent_transcript(&id)
    }

    pub fn open_provider_setup(&mut self) {
        self.composer.close_palette();
        self.composer.reset_browsing();
        // The composer is cleared and stays unused for the whole flow: the key
        // is typed into the overlay's own buffer, never into `input`, because
        // `submit_input` cements the composer to the transcript and persists
        // it to `pluto.db`.
        self.composer.clear();
        self.composer.clear_command_error();
        self.modals
            .set_overlay(OverlayState::provider_setup(ProviderSetupState::new(
                self.selection.provider_choices().to_vec(),
            )));
    }

    /// The provider was added. Close the overlay and record it in the
    /// transcript, since the setup UI itself leaves no trace.
    pub fn finish_provider_setup(&mut self, summary: &str) {
        if matches!(self.modals.overlay(), Some(OverlayState::ProviderSetup(_))) {
            self.modals.close_overlay();
        }
        self.cement_session_update(summary.to_string());
    }

    /// The runtime refused. Hand the reason back to the overlay so the user
    /// can correct it in place rather than reopening and starting over.
    pub fn fail_provider_setup(&mut self, reason: String) {
        match self
            .modals
            .overlay_mut()
            .and_then(OverlayState::provider_setup_mut)
        {
            Some(setup) => setup.fail(reason),
            // The overlay was closed under the in-flight request. The result
            // still has to be visible, or the attempt vanishes silently.
            None => self.cement_session_update(format!("Adding the provider failed: {reason}")),
        }
    }

    pub fn open_agent_picker(&mut self) {
        if self.selection.has_pending_agent_switch() {
            return;
        }
        self.composer.close_palette();
        self.composer.reset_browsing();
        self.composer.clear();
        self.composer.clear_command_error();
        self.modals
            .set_overlay(OverlayState::agent_picker(AgentPickerState::new(
                self.selection.agent_choices().to_vec(),
                self.selection.agent(),
            )));
    }

    /// Open the `/resume` picker over the sessions the runtime reported.
    ///
    /// The list arrives from the effect executor (which reads the engine's
    /// history store) as a `UiCommand`, mirroring the provider-setup
    /// handoff; the model itself stays store-free. The current session is
    /// marked, and it is legal to select it back, so the picker's contract is
    /// the uniform "Enter resumes the highlighted row".
    pub fn open_resume_picker(&mut self, sessions: Vec<SessionChoice>) {
        self.composer.close_palette();
        self.composer.reset_browsing();
        self.composer.clear();
        self.composer.clear_command_error();
        let current = (!self.session_id.is_empty()).then(|| self.session_id.clone());
        self.modals
            .set_overlay(OverlayState::session_picker(SessionPickerState::new(
                sessions, current,
            )));
    }

    /// Open `/permissions` over this workspace's persisted grants.
    ///
    /// Populated by the runtime for the same reason the resume picker is: the
    /// model stays store-free, so the store read happens at the effect
    /// boundary and arrives back as already-rendered rows.
    pub fn open_permissions_picker(&mut self, grants: Vec<GrantChoice>) {
        self.composer.close_palette();
        self.composer.reset_browsing();
        self.composer.clear();
        self.composer.clear_command_error();
        self.modals.set_overlay(OverlayState::permissions_picker(
            PermissionsPickerState::new(grants),
        ));
    }

    pub(crate) fn open_plan_handoff(&mut self, artifact: crate::ui::contract::PlanArtifact) {
        self.composer.close_palette();
        self.composer.reset_browsing();
        self.composer.clear();
        self.composer.clear_command_error();
        self.modals
            .set_overlay(OverlayState::plan_handoff(PlanHandoffState::new(artifact)));
    }

    /// The engine applied the switch. Only here does `agent` move.
    pub(crate) fn accept_agent_switch(&mut self, name: String) -> Option<UiEffect> {
        // A queued switch lands one turn after it was requested, by which time
        // `pending_agent_switch` has been cleared by the queue notice. So the
        // acceptance is honoured either way, and `persist` defaults to true for
        // the queued case — the user asked for it, the delay was ours.
        let persist = self.selection.take_pending_agent_switch().map_or_else(
            || self.selection.take_queued_agent_persist().unwrap_or(true),
            |intent| intent.persist,
        );
        self.selection.clear_queued_agent();
        let unchanged = self.selection.agent() == name;
        if !unchanged {
            self.selection.set_agent(name.clone());
            self.cement_session_update(format!("Agent changed to {}", self.selection.agent()));
        }
        if self.pending_plan_handoff.take().is_some() {
            return Some(UiEffect::SubmitPrompt(
                IMPLEMENTATION_HANDOFF_INSTRUCTION.to_string(),
            ));
        }
        if unchanged {
            return None;
        }
        persist.then_some(UiEffect::PersistPreferences)
    }

    /// The engine accepted the switch but a turn is in flight.
    ///
    /// The pending intent is released here: the request has been answered, and
    /// holding it would block the user from queueing a different agent before
    /// the turn ends.
    pub(crate) fn queue_agent_switch(&mut self, name: String) {
        let persist = self
            .selection
            .take_pending_agent_switch()
            .is_none_or(|intent| intent.persist);
        self.selection.set_queued_agent_persist(Some(persist));
        self.cement_session_update(format!(
            "Agent switch to {name} queued; applies when this turn ends"
        ));
        self.selection.queue_agent(name);
    }

    pub(crate) fn reject_agent_switch(&mut self, name: &str, reason: String) {
        self.selection.clear_pending_agent_switch();
        self.selection.set_queued_agent_persist(None);
        self.pending_plan_handoff = None;
        self.selection.clear_queued_agent();
        self.cement_session_update(format!("Agent switch to {name} rejected: {reason}"));
    }

    /// The modal that is on screen. The renderer and the key router must both
    /// ask this — never `overlay()`/`approval()`, which report presence rather
    /// than frontness and disagreed with each other when both were `Some`.
    /// Route input to the active overlay before any other UI behavior.
    pub(crate) fn handle_overlay_key(&mut self, key: Key) -> Vec<UiEffect> {
        let Some(overlay) = self.modals.overlay_mut() else {
            return Vec::new();
        };
        let action = overlay.handle_key(key);
        match action {
            OverlayAction::Noop => Vec::new(),
            OverlayAction::Close => {
                self.modals.close_overlay();
                Vec::new()
            }
            OverlayAction::Emit(effect) => self.handle_overlay_effect(effect).into_iter().collect(),
            OverlayAction::CloseAndEmit(effect) => {
                self.modals.close_overlay();
                self.handle_overlay_effect(effect).into_iter().collect()
            }
            OverlayAction::CycleSubagent { forward } => {
                self.cycle_child_session(forward).into_iter().collect()
            }
            OverlayAction::ExpandSubagentOutput => {
                if let Some(expansion) = self.subagents.expand_selected_output()
                    && let Some(view) = self
                        .modals
                        .overlay_mut()
                        .and_then(OverlayState::child_session_mut)
                {
                    view.show_item(expansion);
                }
                Vec::new()
            }
        }
    }

    fn handle_overlay_effect(&mut self, effect: UiEffect) -> Option<UiEffect> {
        if let UiEffect::ModelSelectionRejected { id, reason } = &effect {
            let target = if id.is_empty() {
                "the current model filter".to_string()
            } else {
                format!("model {id:?}")
            };
            self.cement_session_update(format!("Cannot select {target}: {reason}"));
            return None;
        }
        let UiEffect::PlanHandoff { choice, artifact } = effect else {
            return self.prepare_overlay_effect(effect);
        };
        match choice {
            PlanHandoffChoice::ImplementHere => {
                self.pending_plan_handoff = Some(artifact);
                self.prepare_overlay_effect(UiEffect::RequestAgentSwitch {
                    name: "build".to_string(),
                    persist: false,
                })
            }
            PlanHandoffChoice::ImplementInNewSession => Some(UiEffect::LaunchSession(
                SessionLaunch::fresh("build", artifact),
            )),
            PlanHandoffChoice::ModifyPlan => {
                self.composer.reset_browsing();
                self.composer.clear();
                self.transcript.cement(LiveContent::Notice(
                    "What would you like to change in the plan?".to_string(),
                ));
                None
            }
        }
    }

    pub(crate) fn prepare_overlay_effect(&mut self, effect: UiEffect) -> Option<UiEffect> {
        if matches!(&effect, UiEffect::RefreshModels { .. }) && !self.model_refresh.enabled() {
            return None;
        }
        if matches!(&effect, UiEffect::RefreshModels { .. }) {
            self.begin_model_refresh();
        }
        if let UiEffect::RequestAgentSwitch { name, persist } = &effect {
            // One request in flight at a time, so a burst of Shift+Tab presses
            // cannot leave the screen holding an intent for an agent the engine
            // never heard about.
            if self.selection.has_pending_agent_switch() {
                return None;
            }
            self.selection.set_pending_agent_switch(AgentSwitchIntent {
                name: name.clone(),
                persist: *persist,
            });
        }
        if let UiEffect::RequestModelSwitch {
            id,
            reasoning_effort,
            persist,
        } = &effect
        {
            if self.selection.has_pending_model_switch() {
                return None;
            }
            self.selection.set_pending_model_switch(ModelSwitchIntent {
                id: id.clone(),
                reasoning_effort: *reasoning_effort,
                persist: *persist,
            });
        }
        Some(effect)
    }
}

use crate::ui::modal::approval::ApprovalResolution;

impl Screen {
    pub fn clear_pending_approval(&mut self) {
        if let Some(approval) = self.modals.approval()
            && approval.subagent_id().is_some()
        {
            return;
        }
        self.modals.close_approval();
        self.transcript.replace_live(LiveContent::Empty);
        self.promote_child_approval();
    }

    pub(crate) fn confirm_approval(&mut self) -> Option<ApprovalResolution> {
        let approval = self.modals.take_approval()?;
        let (resolution, feedback) = approval.resolve();
        if let Some(id) = &resolution.subagent_id {
            self.subagents
                .remove_approval_key(id, &resolution.request_id);
        }
        if resolution.subagent_id.is_none() {
            self.transcript
                .replace_live(feedback.unwrap_or(LiveContent::Empty));
        }
        self.promote_child_approval();
        Some(resolution)
    }
}
