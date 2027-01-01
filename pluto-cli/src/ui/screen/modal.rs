//! Modal opening, precedence, and effects that cross owner boundaries.

use crate::ui::agent_picker::AgentPickerState;
use crate::ui::background_jobs::BackgroundJobsState;
use crate::ui::child_session::{ChildSessionBody, ChildSessionState};
use crate::ui::contract::{
    Key, PlanHandoffChoice, SessionLaunch, SubagentAction, SubagentActionKind,
    SubagentActionRequestId, UiEffect,
};
use crate::ui::overlay::{OverlayAction, OverlayState};
use crate::ui::permissions_picker::{GrantChoice, PermissionsPickerState};
use crate::ui::plan::PlanHandoffState;
use crate::ui::provider_setup::ProviderSetupState;
use crate::ui::session_picker::{SessionChoice, SessionPickerState};
use crate::ui::subagent_picker::{PendingSubagentAction, SubagentDraft, SubagentPickerState};
use crate::ui::transcript::LiveContent;
use pluto_engine::tools::BackgroundUiSnapshot;

use super::selection::{AgentSwitchIntent, ModelSwitchIntent};
use super::{IMPLEMENTATION_HANDOFF_INSTRUCTION, Screen};

impl Screen {
    /// Open the full session view on the selected child. The composer keeps
    /// its text so a half-typed steer survives a look at the child.
    pub(crate) fn open_child_session(&mut self) -> Option<UiEffect> {
        self.open_child_session_with_state(ChildSessionState::new())
    }

    fn open_child_session_from_picker(&mut self) -> Option<UiEffect> {
        self.open_child_session_with_state(ChildSessionState::from_subagent_picker())
    }

    fn open_child_session_with_state(&mut self, view: ChildSessionState) -> Option<UiEffect> {
        let id = self.subagents.selected()?.clone();
        self.modals.set_overlay(OverlayState::child_session(view));
        self.request_subagent_transcript(&id)
    }

    /// Open the grouped child conversation list without touching the root
    /// composer. Repeated runs of one child session start on the latest row.
    pub(crate) fn open_subagent_picker(&mut self) {
        let conversations = self.subagents.conversations();
        let current = self
            .subagents
            .selected_child()
            .map(|child| child.conversation_session_id().to_owned());
        let selected = current
            .filter(|session_id| {
                conversations
                    .iter()
                    .any(|row| row.session_id == *session_id)
            })
            .or_else(|| conversations.first().map(|row| row.session_id.clone()));
        self.modals
            .set_overlay(OverlayState::subagent_picker(SubagentPickerState::new(
                selected,
            )));
    }

    fn move_subagent_picker_selection(&mut self, forward: bool) {
        let conversations = self.subagents.conversations();
        if conversations.is_empty() {
            return;
        }
        let selected_session = self
            .modals
            .overlay()
            .and_then(OverlayState::subagent_picker_ref)
            .and_then(SubagentPickerState::selected_session_id);
        let current = conversations
            .iter()
            .position(|row| Some(row.session_id.as_str()) == selected_session)
            .or(Some(0));
        let next = match (current, forward) {
            (Some(index), true) => Some((index + 1).min(conversations.len() - 1)),
            (Some(index), false) => Some(index.saturating_sub(1)),
            (None, _) => None,
        };
        let Some(row) = next.and_then(|index| conversations.get(index)) else {
            return;
        };
        let session_id = row.session_id.clone();
        if let Some(picker) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::subagent_picker_mut)
        {
            picker.select_session(Some(session_id));
        }
    }

    fn selected_subagent_conversation(
        &self,
    ) -> Option<crate::ui::screen::subagents::SubagentConversation> {
        let session_id = self
            .modals
            .overlay()
            .and_then(OverlayState::subagent_picker_ref)
            .and_then(SubagentPickerState::selected_session_id);
        let conversations = self.subagents.conversations();
        match session_id {
            Some(session_id) => conversations
                .into_iter()
                .find(|row| row.session_id == session_id),
            None => conversations.into_iter().next(),
        }
    }

    fn start_subagent_action(&mut self, kind: SubagentActionKind) -> Option<UiEffect> {
        let Some(target) = self.selected_subagent_conversation() else {
            if let Some(picker) = self
                .modals
                .overlay_mut()
                .and_then(OverlayState::subagent_picker_mut)
            {
                picker.fail_cancel("No subagent conversation is selected.");
            }
            return None;
        };
        match kind {
            SubagentActionKind::Message if !target.is_live() => {
                let notice = if target.is_recovery_pending() {
                    "This child needs recovery and is not running. Press f to follow up."
                } else {
                    "This child has finished. Press f to follow up."
                };
                if let Some(picker) = self
                    .modals
                    .overlay_mut()
                    .and_then(OverlayState::subagent_picker_mut)
                {
                    picker.fail_cancel(notice);
                }
                None
            }
            SubagentActionKind::FollowUp if target.is_live() => {
                if let Some(picker) = self
                    .modals
                    .overlay_mut()
                    .and_then(OverlayState::subagent_picker_mut)
                {
                    picker.fail_cancel("Follow-up is available after the child finishes.");
                }
                None
            }
            SubagentActionKind::FollowUp if self.turn.is_busy() => {
                if let Some(picker) = self
                    .modals
                    .overlay_mut()
                    .and_then(OverlayState::subagent_picker_mut)
                {
                    picker.fail_cancel("Follow-up is available when the root is idle.");
                }
                None
            }
            SubagentActionKind::Message | SubagentActionKind::FollowUp => {
                let draft = SubagentDraft {
                    target_id: target.id,
                    ordinal: target.ordinal,
                    kind,
                    text: String::new(),
                };
                if let Some(picker) = self
                    .modals
                    .overlay_mut()
                    .and_then(OverlayState::subagent_picker_mut)
                {
                    picker.begin_edit(draft);
                }
                None
            }
            SubagentActionKind::Cancel if !target.is_live() => {
                let notice = if target.is_recovery_pending() {
                    "No live child is running for this row. Press f to follow up."
                } else {
                    "This child has already finished."
                };
                if let Some(picker) = self
                    .modals
                    .overlay_mut()
                    .and_then(OverlayState::subagent_picker_mut)
                {
                    picker.fail_cancel(notice);
                }
                None
            }
            SubagentActionKind::Cancel => {
                let request = self.next_subagent_action_request();
                if let Some(picker) = self
                    .modals
                    .overlay_mut()
                    .and_then(OverlayState::subagent_picker_mut)
                {
                    picker.set_pending(PendingSubagentAction {
                        request,
                        target_id: target.id.clone(),
                        ordinal: target.ordinal,
                        kind,
                        draft: String::new(),
                    });
                }
                Some(UiEffect::ExecuteSubagentAction {
                    id: target.id,
                    ordinal: target.ordinal,
                    request,
                    action: SubagentAction::Cancel,
                })
            }
        }
    }

    fn submit_subagent_draft(&mut self, draft: SubagentDraft) -> Option<UiEffect> {
        let action = match draft.kind {
            SubagentActionKind::Message => SubagentAction::Message(draft.text.clone()),
            SubagentActionKind::FollowUp => SubagentAction::FollowUp(draft.text.clone()),
            SubagentActionKind::Cancel => return None,
        };
        if draft.kind == SubagentActionKind::FollowUp && self.turn.is_busy() {
            if let Some(picker) = self
                .modals
                .overlay_mut()
                .and_then(OverlayState::subagent_picker_mut)
            {
                picker.fail_before_dispatch(
                    Some(draft),
                    "Follow-up is available when the root is idle.",
                );
            }
            return None;
        }
        let request = self.next_subagent_action_request();
        if let Some(picker) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::subagent_picker_mut)
        {
            picker.set_pending(PendingSubagentAction {
                request,
                target_id: draft.target_id.clone(),
                ordinal: draft.ordinal,
                kind: draft.kind,
                draft: draft.text,
            });
        }
        Some(UiEffect::ExecuteSubagentAction {
            id: draft.target_id,
            ordinal: draft.ordinal,
            request,
            action,
        })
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

    pub fn open_background_jobs(&mut self, snapshot: BackgroundUiSnapshot) {
        self.background_active_count = snapshot.jobs.iter().filter(|job| job.is_active).count();
        self.composer.close_palette();
        self.composer.clear_command_error();
        self.modals.set_overlay(OverlayState::background_jobs(
            BackgroundJobsState::new_list(snapshot),
        ));
    }

    pub fn update_background_jobs_snapshot(&mut self, snapshot: BackgroundUiSnapshot) {
        self.background_active_count = snapshot.jobs.iter().filter(|job| job.is_active).count();
        if let Some(OverlayState::BackgroundJobs(state)) = self.modals.overlay_mut() {
            state.apply_snapshot(snapshot);
        }
    }

    pub(crate) fn background_active_count(&self) -> usize {
        self.background_active_count
    }

    pub(crate) fn background_detail_active(&self) -> bool {
        matches!(
            self.modals.overlay(),
            Some(OverlayState::BackgroundJobs(state)) if state.is_detail_active()
        )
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
            OverlayAction::ReturnToSubagentPicker => {
                self.open_subagent_picker();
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
            OverlayAction::MoveSubagentPicker { forward } => {
                self.move_subagent_picker_selection(forward);
                Vec::new()
            }
            OverlayAction::OpenSelectedSubagent => {
                let Some(target) = self.selected_subagent_conversation() else {
                    return Vec::new();
                };
                self.subagents.select(&target.id);
                self.open_child_session_from_picker().into_iter().collect()
            }
            OverlayAction::StartSubagentAction(kind) => {
                self.start_subagent_action(kind).into_iter().collect()
            }
            OverlayAction::SubmitSubagentAction { draft } => {
                self.submit_subagent_draft(draft).into_iter().collect()
            }
        }
    }

    pub(crate) fn finish_subagent_action(
        &mut self,
        id: &pluto_engine::identity::SubagentId,
        ordinal: u16,
        request: SubagentActionRequestId,
        kind: SubagentActionKind,
        result: Result<(), String>,
    ) {
        let continuation_finished = kind == SubagentActionKind::FollowUp
            && result.is_ok()
            && self
                .modals
                .overlay()
                .and_then(OverlayState::subagent_picker_ref)
                .and_then(SubagentPickerState::pending)
                .is_some_and(|pending| {
                    pending.request == request
                        && self
                            .subagents
                            .continuation_finished_after(&pending.target_id)
                });
        let feedback = match &result {
            Ok(()) => match kind {
                SubagentActionKind::Message => format!("Message sent to #{}.", ordinal),
                SubagentActionKind::Cancel => format!("Interrupt requested for #{}.", ordinal),
                SubagentActionKind::FollowUp => format!("Follow-up started for #{}.", ordinal),
            },
            Err(reason) => reason.clone(),
        };
        let accepted = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::subagent_picker_mut)
            .is_some_and(|picker| picker.finish_action(request, result, continuation_finished));
        if !accepted {
            self.cement_session_update(feedback);
        }
        if self.subagents.get(id).is_none() {
            tracing::debug!(subagent_id = %id, "subagent action result named a child no longer present in the UI");
        }
    }

    pub(crate) fn clear_finished_follow_up_notice(
        &mut self,
        terminal_id: &pluto_engine::identity::SubagentId,
        terminal_run_ordinal: u16,
    ) {
        let Some(source_id) = self
            .modals
            .overlay()
            .and_then(OverlayState::subagent_picker_ref)
            .and_then(SubagentPickerState::follow_up_source_id)
            .cloned()
        else {
            return;
        };
        if !self
            .subagents
            .is_finished_continuation(&source_id, terminal_id, terminal_run_ordinal)
        {
            return;
        }
        if let Some(picker) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::subagent_picker_mut)
        {
            picker.clear_finished_follow_up(&source_id);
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

use crate::ui::modal::approval::{ApprovalProgress, ApprovalResolution, ApprovalSource};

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

    /// `None` also if the same request goes on with its next step.
    pub(crate) fn confirm_approval(&mut self) -> Option<ApprovalResolution> {
        let approval = self.modals.take_approval()?;
        let (resolution, feedback) = match approval.resolve() {
            ApprovalProgress::NextStep(approval) => {
                self.modals.set_approval(approval);
                return None;
            }
            ApprovalProgress::Resolved(resolution, feedback) => (resolution, feedback),
        };
        match &resolution.source {
            ApprovalSource::Subagent(id) => self
                .subagents
                .remove_approval_key(id, &resolution.request_id),
            ApprovalSource::Root { .. } => self
                .transcript
                .replace_live(feedback.unwrap_or(LiveContent::Empty)),
        }
        self.promote_child_approval();
        Some(resolution)
    }
}
