//! `Selection` — the active agent/model pair, their catalogs, the pending
//! switch intents awaiting engine acknowledgement, and the agent switch the
//! engine has queued to apply at the end of the current turn.

use std::collections::BTreeMap;

use pluto_engine::config::{ModelDescriptor, ReasoningEffort};

use crate::ui::agent_picker::AgentChoice;
use crate::ui::model_picker::ModelChoice;
use crate::ui::provider_setup::ProviderOption;

use crate::ui::transcript::{LiveContent, SpinnerDetail};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentSwitchIntent {
    pub(crate) name: String,
    pub(crate) persist: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelSwitchIntent {
    pub(crate) id: String,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    pub(crate) persist: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelSwitchCommit {
    pub(crate) persist: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModelSwitchError {
    MissingPending { id: String },
    Mismatched { requested: String, received: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Selection {
    model: String,
    /// The active agent's name, persisted as `[agent] active` on switch.
    /// Unlike the `Mode` enum it replaced, this is only ever set from an
    /// engine `AgentSwitchAccepted` — the UI never decides on its own that
    /// the agent changed.
    agent: String,
    reasoning_effort: Option<ReasoningEffort>,
    model_choices: Vec<ModelChoice>,
    agent_choices: Vec<AgentChoice>,
    provider_choices: Vec<ProviderOption>,
    pending_model_switch: Option<ModelSwitchIntent>,
    pending_agent_switch: Option<AgentSwitchIntent>,
    /// Agent the engine has queued to apply at the end of the current turn.
    /// Rendered next to the active one so a deferred switch is visible rather
    /// than looking like a dropped keystroke.
    queued_agent: Option<String>,
    queued_agent_persist: Option<bool>,
}

impl Selection {
    pub(crate) fn new() -> Self {
        Self {
            model: String::new(),
            agent: "build".to_string(),
            reasoning_effort: None,
            model_choices: Vec::new(),
            agent_choices: Vec::new(),
            provider_choices: Vec::new(),
            pending_model_switch: None,
            pending_agent_switch: None,
            queued_agent: None,
            queued_agent_persist: None,
        }
    }

    pub(crate) fn model(&self) -> &str {
        &self.model
    }

    pub(crate) fn set_model(&mut self, id: String) {
        self.model = id;
    }

    pub(crate) fn agent(&self) -> &str {
        &self.agent
    }

    pub(crate) fn set_agent(&mut self, name: String) {
        self.agent = name;
    }

    pub(crate) fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.reasoning_effort
    }

    pub(crate) fn set_reasoning_effort(&mut self, effort: Option<ReasoningEffort>) {
        self.reasoning_effort = effort;
    }

    pub(crate) fn set_model_catalog(&mut self, models: &BTreeMap<String, ModelDescriptor>) {
        self.model_choices = models.values().map(ModelChoice::from_descriptor).collect();
    }

    pub(crate) fn set_agent_catalog(&mut self, agents: Vec<AgentChoice>) {
        self.agent_choices = agents;
    }

    pub(crate) fn set_provider_catalog(&mut self, providers: Vec<ProviderOption>) {
        self.provider_choices = providers;
    }

    pub(crate) fn model_choices(&self) -> &[ModelChoice] {
        &self.model_choices
    }

    pub(crate) fn agent_choices(&self) -> &[AgentChoice] {
        &self.agent_choices
    }

    pub(crate) fn provider_choices(&self) -> &[ProviderOption] {
        &self.provider_choices
    }

    #[cfg(test)]
    pub(crate) fn pending_model_switch(&self) -> Option<&ModelSwitchIntent> {
        self.pending_model_switch.as_ref()
    }

    pub(crate) fn set_pending_model_switch(&mut self, intent: ModelSwitchIntent) {
        self.pending_model_switch = Some(intent);
    }

    pub(crate) fn take_pending_agent_switch(&mut self) -> Option<AgentSwitchIntent> {
        self.pending_agent_switch.take()
    }

    pub(crate) fn set_pending_agent_switch(&mut self, intent: AgentSwitchIntent) {
        self.pending_agent_switch = Some(intent);
    }

    pub(crate) fn clear_pending_agent_switch(&mut self) {
        self.pending_agent_switch = None;
    }

    /// Whether an agent switch is awaiting engine acknowledgement.
    pub(crate) fn has_pending_agent_switch(&self) -> bool {
        self.pending_agent_switch.is_some()
    }

    /// Whether a model switch is awaiting engine acknowledgement.
    pub(crate) fn has_pending_model_switch(&self) -> bool {
        self.pending_model_switch.is_some()
    }

    pub(crate) fn take_queued_agent_persist(&mut self) -> Option<bool> {
        self.queued_agent_persist.take()
    }

    pub(crate) fn set_queued_agent_persist(&mut self, persist: Option<bool>) {
        self.queued_agent_persist = persist;
    }

    pub(crate) fn queued_agent(&self) -> Option<&str> {
        self.queued_agent.as_deref()
    }

    pub(crate) fn queue_agent(&mut self, name: String) {
        self.queued_agent = Some(name);
    }

    pub(crate) fn clear_queued_agent(&mut self) {
        self.queued_agent = None;
    }

    /// The provider/model pair for a newly-started turn. The state band needs
    /// this even when phased live rendering is off, so it stays a screen-level
    /// presentation fact rather than being inferred from a renderer-specific
    /// spinner payload.
    pub(crate) fn spinner_detail(&self) -> SpinnerDetail {
        if let Some(choice) = self
            .model_choices
            .iter()
            .find(|choice| choice.id == self.model)
        {
            return SpinnerDetail {
                provider: choice.provider.clone(),
                model: choice.display_name.clone(),
            };
        }

        let (provider, model) = self
            .model
            .split_once('/')
            .map_or(("provider", self.model.as_str()), |(provider, model)| {
                (provider, model)
            });
        SpinnerDetail {
            provider: provider.to_string(),
            model: model.to_string(),
        }
    }

    pub(crate) fn next_agent(&self) -> Option<String> {
        if self.has_pending_agent_switch() || self.agent_choices.len() < 2 {
            return None;
        }
        let index = self
            .agent_choices
            .iter()
            .position(|choice| choice.name == self.agent)
            .unwrap_or(0);
        Some(
            self.agent_choices[(index + 1) % self.agent_choices.len()]
                .name
                .clone(),
        )
    }

    /// Admit an engine acknowledgement and commit the active selection. The
    /// engine response is the only input allowed to move `model`; callers
    /// sequence the resulting persistence and transcript effects separately.
    pub(crate) fn accept_model_switch(
        &mut self,
        id: String,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<ModelSwitchCommit, ModelSwitchError> {
        let Some(intent) = self.pending_model_switch.as_ref() else {
            return Err(ModelSwitchError::MissingPending { id });
        };
        if intent.id != id || intent.reasoning_effort != reasoning_effort {
            return Err(ModelSwitchError::Mismatched {
                requested: intent.id.clone(),
                received: id,
            });
        }
        let persist = intent.persist;
        self.pending_model_switch = None;
        self.model = id;
        self.reasoning_effort = reasoning_effort;
        Ok(ModelSwitchCommit { persist })
    }

    pub(crate) fn reject_model_switch(&mut self, id: &str) -> Result<(), ModelSwitchError> {
        let Some(intent) = self.pending_model_switch.as_ref() else {
            return Err(ModelSwitchError::MissingPending { id: id.to_string() });
        };
        if intent.id != id {
            return Err(ModelSwitchError::Mismatched {
                requested: intent.id.clone(),
                received: id.to_string(),
            });
        }
        self.pending_model_switch = None;
        Ok(())
    }
}

use crate::ui::model_picker::ModelPickerState;
use crate::ui::overlay::OverlayState;

use super::Screen;

impl Screen {
    pub(crate) fn cement_model_switch_rejection(&mut self, id: &str, reason: &str) {
        self.transcript.cement(LiveContent::Notice(format!(
            "Model switch to {id} rejected: {reason}"
        )));
    }

    /// Record the active model id (see `.model`). Called at bootstrap and by
    /// `/model` dispatch; the string shown in the status line and later persisted
    /// as `default_model`.
    pub fn set_model(&mut self, id: String) {
        self.selection.set_model(id);
        // A model the user just chose is listed by definition; leaving the
        // flag set would caption the new selection with the old one's warning.
        self.model_refresh.clear_no_longer_listed();
    }

    pub fn set_model_catalog(&mut self, models: &BTreeMap<String, ModelDescriptor>) {
        self.selection.set_model_catalog(models);
        let choices = self.selection.model_choices().to_vec();
        let providers = self.model_refresh.provider_names().to_vec();
        if let Some(picker) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::model_picker_mut)
        {
            picker.replace_models(choices, providers);
        }
    }

    pub fn set_model_provider_names(&mut self, providers: Vec<String>) {
        self.model_refresh.set_provider_names(providers);
        let choices = self.selection.model_choices().to_vec();
        let providers = self.model_refresh.provider_names().to_vec();
        if let Some(picker) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::model_picker_mut)
        {
            picker.replace_models(choices, providers);
        }
    }

    pub fn begin_model_refresh(&mut self) {
        if !self.model_refresh.begin() {
            return;
        }
        if let Some(picker) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::model_picker_mut)
        {
            picker.set_refreshing(true);
        }
    }

    pub fn open_model_picker(&mut self) {
        if self.selection.has_pending_model_switch() {
            return;
        }
        self.composer.close_palette();
        self.composer.reset_browsing();
        self.composer.clear();
        self.composer.clear_command_error();
        self.modals.set_overlay(OverlayState::model_picker(
            ModelPickerState::with_provider_names(
                self.selection.model_choices().to_vec(),
                self.model_refresh.provider_names().to_vec(),
                self.selection.model(),
                self.selection.reasoning_effort(),
            ),
        ));
        // A picker opened mid-refresh, or after one landed, inherits what the
        // screen already knows. Without this it would open blank and only fill
        // in if another refresh happened to complete while it was up.
        let refreshing = self.model_refresh.refreshing();
        let snapshot = self.model_refresh.snapshot().clone();
        if let Some(picker) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::model_picker_mut)
        {
            picker.set_refreshing(refreshing);
            picker.set_refresh(snapshot);
        }
    }
}
