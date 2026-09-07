//! `Selection` — the active agent/model pair, their catalogs, the pending
//! switch intents awaiting engine acknowledgement, and the agent switch the
//! engine has queued to apply at the end of the current turn.

use std::collections::BTreeMap;

use pluto_engine::config::{ModelDescriptor, ReasoningEffort};

use crate::ui::agent_picker::AgentChoice;
use crate::ui::model_picker::ModelChoice;
use crate::ui::provider_setup::ProviderOption;

use super::{AgentSwitchIntent, ModelSwitchIntent, SpinnerDetail};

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
    /// Turn-relative tick when the most recent nonempty provider stream chunk
    /// arrived. A completed tool must not refresh this: after tool work
    /// settles, the state band needs to distinguish a fresh model update from
    /// a quiet wait for the model's next event.
    model_updated_tick: Option<usize>,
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
            model_updated_tick: None,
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

    pub(crate) fn pending_model_switch(&self) -> Option<&ModelSwitchIntent> {
        self.pending_model_switch.as_ref()
    }

    pub(crate) fn set_pending_model_switch(&mut self, intent: ModelSwitchIntent) {
        self.pending_model_switch = Some(intent);
    }

    pub(crate) fn clear_pending_model_switch(&mut self) {
        self.pending_model_switch = None;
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

    pub(crate) fn note_model_update(&mut self, tick: usize) {
        self.model_updated_tick = Some(tick);
    }

    pub(crate) fn clear_model_update(&mut self) {
        self.model_updated_tick = None;
    }

    pub(crate) fn model_updated_tick(&self) -> Option<usize> {
        self.model_updated_tick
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
}
