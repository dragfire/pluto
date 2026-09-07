use std::collections::{BTreeMap, BTreeSet};

use pluto_engine::config::{CapabilityEvidence, ModelCapability, ModelDescriptor, ReasoningEffort};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    pub id: String,
    pub provider: String,
    pub display_name: String,
    pub capabilities: Vec<ModelCapability>,
    pub support_efforts: Vec<ReasoningEffort>,
    pub tool_support: CapabilityEvidence,
}

impl ModelChoice {
    pub fn from_descriptor(descriptor: &ModelDescriptor) -> Self {
        let reasoning_supported = descriptor.supports_reasoning();
        Self {
            id: descriptor.id.clone(),
            provider: descriptor.provider.clone(),
            display_name: descriptor
                .display_name
                .clone()
                .unwrap_or_else(|| descriptor.wire_model.clone()),
            // A catalog may contain a reasoning flag or effort list from a
            // metadata source without proving that this provider adapter can
            // encode the corresponding request. Keep those facts in the
            // engine descriptor, but do not expose a picker control until the
            // adapter wire mapping and at least one supported option agree.
            capabilities: if reasoning_supported {
                descriptor.capabilities.clone()
            } else {
                descriptor
                    .capabilities
                    .iter()
                    .copied()
                    .filter(|capability| {
                        !matches!(
                            capability,
                            ModelCapability::Thinking | ModelCapability::AlwaysThinking
                        )
                    })
                    .collect()
            },
            support_efforts: if reasoning_supported {
                descriptor.support_efforts.clone()
            } else {
                Vec::new()
            },
            tool_support: descriptor.tool_support,
        }
    }

    pub fn supports_thinking(&self) -> bool {
        self.capabilities.iter().any(|cap| {
            matches!(
                cap,
                ModelCapability::Thinking | ModelCapability::AlwaysThinking
            )
        }) || !self.support_efforts.is_empty()
    }

    pub fn always_thinking(&self) -> bool {
        self.capabilities.contains(&ModelCapability::AlwaysThinking)
    }

    pub fn effort_options(&self) -> Vec<Option<ReasoningEffort>> {
        if !self.supports_thinking() {
            return vec![None];
        }
        let mut options = Vec::new();
        if !self.always_thinking() {
            options.push(None);
        }
        options.extend(self.support_efforts.iter().copied().map(Some));
        options
    }

    pub fn is_agent_eligible(&self) -> bool {
        self.tool_support == CapabilityEvidence::Supported
    }

    pub fn tool_support_label(&self) -> &'static str {
        match self.tool_support {
            CapabilityEvidence::Supported => "Tools confirmed",
            CapabilityEvidence::Unsupported => "Tools incompatible",
            CapabilityEvidence::Unknown => "Tool support unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSelection {
    pub id: String,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub persist: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSelectionError {
    pub id: String,
    pub reason: String,
}

/// How the last refresh changed one model that is still listed. A removal has
/// no row to annotate, so it is not a variant here — it is reported as a count
/// in the picker's message line instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowChange {
    Added,
    Changed,
}

/// What the last refresh established about one provider.
///
/// `checked_at` is the last *successful* enumeration, which is why a failure
/// does not clear it: the models on screen came from that enumeration, and
/// blanking the age would claim they have no provenance. The failure sits
/// beside the age rather than replacing it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderFreshness {
    checked_at: Option<u64>,
    failure: Option<String>,
    cached_models: usize,
}

impl ProviderFreshness {
    pub fn new(checked_at: Option<u64>) -> Self {
        Self {
            checked_at,
            failure: None,
            cached_models: 0,
        }
    }

    pub fn failed(mut self, reason: impl Into<String>, cached_models: usize) -> Self {
        self.failure = Some(reason.into());
        self.cached_models = cached_models;
        self
    }

    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    pub fn cached_models(&self) -> usize {
        self.cached_models
    }

    /// Seconds since this provider was last enumerated, against a clock the
    /// caller supplies. A clock that moved backwards saturates to zero rather
    /// than reporting a negative age as an enormous one.
    pub fn age_secs(&self, now_unix: u64) -> Option<u64> {
        self.checked_at
            .map(|checked| now_unix.saturating_sub(checked))
    }
}

/// The facts the last refresh produced, in the picker's own vocabulary.
///
/// Deliberately not a rendered string. The previous design stored the finished
/// sentence "Updated just now", which the picker then replayed on every later
/// open — the wording outlived the moment that made it true. Storing the
/// timestamp instead makes the age a function of when it is read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefreshSnapshot {
    providers: BTreeMap<String, ProviderFreshness>,
    added: BTreeSet<String>,
    updated: BTreeSet<String>,
    removed: usize,
    rejected: usize,
}

impl RefreshSnapshot {
    pub fn new(
        providers: BTreeMap<String, ProviderFreshness>,
        added: BTreeSet<String>,
        updated: BTreeSet<String>,
        removed: usize,
        rejected: usize,
    ) -> Self {
        Self {
            providers,
            added,
            updated,
            removed,
            rejected,
        }
    }

    pub fn provider(&self, provider: &str) -> Option<&ProviderFreshness> {
        self.providers.get(provider)
    }

    /// Providers whose last refresh failed, in name order.
    pub fn failures(&self) -> impl Iterator<Item = (&str, &ProviderFreshness)> {
        self.providers
            .iter()
            .filter(|(_, freshness)| freshness.failure.is_some())
            .map(|(name, freshness)| (name.as_str(), freshness))
    }

    pub fn change(&self, model_id: &str) -> Option<RowChange> {
        if self.added.contains(model_id) {
            Some(RowChange::Added)
        } else if self.updated.contains(model_id) {
            Some(RowChange::Changed)
        } else {
            None
        }
    }

    pub fn removed(&self) -> usize {
        self.removed
    }

    pub fn rejected(&self) -> usize {
        self.rejected
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPickerState {
    models: Vec<ModelChoice>,
    providers: Vec<String>,
    provider_index: usize,
    selected: usize,
    scroll: usize,
    search: String,
    effort_index: usize,
    current_effort: Option<ReasoningEffort>,
    refreshing: bool,
    refresh: RefreshSnapshot,
}

impl ModelPickerState {
    pub fn new(
        models: Vec<ModelChoice>,
        current_model: &str,
        current_effort: Option<ReasoningEffort>,
    ) -> Self {
        Self::with_provider_names(models, Vec::new(), current_model, current_effort)
    }

    pub fn with_provider_names(
        models: Vec<ModelChoice>,
        provider_names: Vec<String>,
        current_model: &str,
        current_effort: Option<ReasoningEffort>,
    ) -> Self {
        let mut providers = BTreeSet::new();
        providers.extend(provider_names);
        providers.extend(models.iter().map(|model| model.provider.clone()));
        let mut providers = providers.into_iter().collect::<Vec<_>>();
        providers.insert(0, "All".to_string());
        let selected = models
            .iter()
            .position(|model| model.id == current_model)
            .unwrap_or(0);
        let mut state = Self {
            models,
            providers,
            provider_index: 0,
            selected,
            scroll: selected.saturating_sub(7),
            search: String::new(),
            effort_index: 0,
            current_effort,
            refreshing: false,
            refresh: RefreshSnapshot::default(),
        };
        state.sync_effort();
        state
    }

    pub fn models(&self) -> &[ModelChoice] {
        &self.models
    }

    pub fn providers(&self) -> &[String] {
        &self.providers
    }

    pub fn provider_index(&self) -> usize {
        self.provider_index
    }

    pub fn refresh_scope(&self) -> pluto_engine::models::RefreshScope {
        match self.providers.get(self.provider_index).map(String::as_str) {
            Some("All") | None => pluto_engine::models::RefreshScope::All,
            Some(provider) => pluto_engine::models::RefreshScope::Provider(
                pluto_engine::models::ProviderId::from(provider),
            ),
        }
    }

    pub fn search(&self) -> &str {
        &self.search
    }

    pub fn selected_model(&self) -> Option<&ModelChoice> {
        self.filtered_indices()
            .get(self.selected)
            .and_then(|index| self.models.get(*index))
    }

    pub fn is_selected_model(&self, index: usize) -> bool {
        self.filtered_indices().get(self.selected) == Some(&index)
    }

    pub fn selected_effort(&self) -> Option<ReasoningEffort> {
        self.selected_model()
            .and_then(|model| model.effort_options().get(self.effort_index).copied())
            .flatten()
    }

    pub fn effort_options(&self) -> Vec<Option<ReasoningEffort>> {
        self.selected_model()
            .map_or_else(|| vec![None], ModelChoice::effort_options)
    }

    pub fn current_effort(&self) -> Option<ReasoningEffort> {
        self.current_effort
    }

    pub fn refreshing(&self) -> bool {
        self.refreshing
    }

    pub fn refresh(&self) -> &RefreshSnapshot {
        &self.refresh
    }

    pub fn set_refreshing(&mut self, refreshing: bool) {
        self.refreshing = refreshing;
    }

    pub fn set_refresh(&mut self, refresh: RefreshSnapshot) {
        self.refresh = refresh;
    }

    pub fn is_selected_effort(&self, effort: Option<ReasoningEffort>) -> bool {
        self.selected_effort() == effort
    }

    pub fn filtered_indices(&self) -> Vec<usize> {
        let provider = self.providers.get(self.provider_index).map(String::as_str);
        let query = self.search.to_ascii_lowercase();
        self.models
            .iter()
            .enumerate()
            .filter(|(_, model)| {
                let provider_match =
                    provider.is_none_or(|provider| provider == "All" || model.provider == provider);
                let search_match = query.is_empty()
                    || model.display_name.to_ascii_lowercase().contains(&query)
                    || model.id.to_ascii_lowercase().contains(&query);
                provider_match && search_match
            })
            .map(|(index, _)| index)
            .collect()
    }

    pub fn visible_indices(&self, limit: usize) -> (Vec<usize>, usize) {
        let filtered = self.filtered_indices();
        let start = self.scroll.min(filtered.len());
        let end = (start + limit).min(filtered.len());
        (
            filtered[start..end].to_vec(),
            filtered.len().saturating_sub(end),
        )
    }

    pub fn search_push(&mut self, character: char) {
        if !character.is_control() {
            self.search.push(character);
            self.reset_selection();
        }
    }

    pub fn search_pop(&mut self) {
        self.search.pop();
        self.reset_selection();
    }

    pub fn next_provider(&mut self) {
        if !self.providers.is_empty() {
            self.provider_index = (self.provider_index + 1) % self.providers.len();
            self.reset_selection();
        }
    }

    pub fn previous_provider(&mut self) {
        if !self.providers.is_empty() {
            self.provider_index =
                (self.provider_index + self.providers.len() - 1) % self.providers.len();
            self.reset_selection();
        }
    }

    pub fn move_selection(&mut self, delta: isize) {
        let count = self.filtered_indices().len();
        if count == 0 {
            return;
        }
        self.selected = if delta.is_negative() {
            self.selected.saturating_sub(delta.unsigned_abs())
        } else {
            (self.selected + delta as usize).min(count - 1)
        };
        self.scroll = self.scroll.min(self.selected);
        if self.selected >= self.scroll + 8 {
            self.scroll = self.selected - 7;
        }
        self.sync_effort();
    }

    pub fn move_effort(&mut self, delta: isize) {
        let count = self.effort_options().len();
        if count == 0 {
            return;
        }
        self.effort_index = if delta.is_negative() {
            self.effort_index.saturating_sub(delta.unsigned_abs())
        } else {
            (self.effort_index + delta as usize).min(count - 1)
        };
    }

    pub fn selection(&self, persist: bool) -> Option<ModelSelection> {
        self.selection_result(persist).ok()
    }

    pub fn selection_result(&self, persist: bool) -> Result<ModelSelection, ModelSelectionError> {
        let Some(model) = self.selected_model() else {
            return Err(ModelSelectionError {
                id: String::new(),
                reason: "no model is available in this filter".to_string(),
            });
        };
        if !model.is_agent_eligible() {
            let reason = match model.tool_support {
                CapabilityEvidence::Unknown => format!(
                    "{} has unknown tool support. Add `[models.{}] supports_tools = true` after verifying that endpoint accepts agent tool calls.",
                    model.tool_support_label(),
                    model.id
                ),
                CapabilityEvidence::Unsupported => format!(
                    "{} reports that this model cannot accept tools; choose a compatible model or verify an explicit override for `[models.{}]`.",
                    model.tool_support_label(),
                    model.id
                ),
                CapabilityEvidence::Supported => String::new(),
            };
            return Err(ModelSelectionError {
                id: model.id.clone(),
                reason,
            });
        }
        Ok(ModelSelection {
            id: model.id.clone(),
            reasoning_effort: self.selected_effort(),
            persist,
        })
    }

    /// Replace facts while the picker remains open. Search, provider filter,
    /// effort, and the highlighted id are all carried across; if that id was
    /// removed, the nearest remaining row is highlighted without emitting a
    /// model switch.
    pub fn replace_models(&mut self, models: Vec<ModelChoice>, provider_names: Vec<String>) {
        let highlighted = self.selected_model().map(|model| model.id.clone());
        let provider = self.providers.get(self.provider_index).cloned();
        self.models = models;
        let mut providers = BTreeSet::new();
        providers.extend(provider_names);
        providers.extend(self.models.iter().map(|model| model.provider.clone()));
        self.providers = providers.into_iter().collect();
        self.providers.insert(0, "All".to_string());
        self.provider_index = provider
            .and_then(|provider| self.providers.iter().position(|name| name == &provider))
            .unwrap_or(0);
        let filtered = self.filtered_indices();
        self.selected = highlighted
            .and_then(|id| {
                filtered
                    .iter()
                    .position(|index| self.models[*index].id == id)
            })
            .unwrap_or_else(|| self.selected.min(filtered.len().saturating_sub(1)));
        self.scroll = self.selected.saturating_sub(7);
        self.sync_effort();
    }

    fn reset_selection(&mut self) {
        let count = self.filtered_indices().len();
        self.selected = self.selected.min(count.saturating_sub(1));
        self.scroll = self.selected.saturating_sub(7);
        self.sync_effort();
    }

    fn sync_effort(&mut self) {
        let options = self.effort_options();
        self.effort_index = self
            .current_effort
            .and_then(|effort| options.iter().position(|option| *option == Some(effort)))
            .unwrap_or_else(|| {
                options
                    .iter()
                    .position(|option| option.is_some_and(|effort| effort == ReasoningEffort::High))
                    .unwrap_or(0)
            });
    }
}

#[cfg(test)]
mod persist_tests {
    use super::*;

    fn choices() -> Vec<ModelChoice> {
        vec![ModelChoice {
            id: "provider/model".to_string(),
            display_name: "Model".to_string(),
            provider: "provider".to_string(),
            support_efforts: Vec::new(),
            capabilities: Vec::new(),
            tool_support: CapabilityEvidence::Supported,
        }]
    }

    /// Selecting a model persists it whether or not a default already exists:
    /// the first-run case and the everyday switch share one rule, so the
    /// picker can never leave a session without a default it must reopen on
    /// the next launch.
    #[test]
    fn selection_persists_with_or_without_an_existing_default() {
        for current_model in ["", "provider/model"] {
            let picker = ModelPickerState::new(choices(), current_model, None);
            assert_eq!(
                picker.selection(true).map(|selection| selection.persist),
                Some(true),
                "current_model = {current_model:?}"
            );
        }
    }

    /// The session-only scope is the explicit opt-in alternative to
    /// persistence, never a default a keystroke has to dodge.
    #[test]
    fn session_only_selection_is_an_opt_in_flag() {
        let picker = ModelPickerState::new(choices(), "provider/model", None);
        assert_eq!(
            picker.selection(false).map(|selection| selection.persist),
            Some(false)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str, provider: &str, capabilities: Vec<ModelCapability>) -> ModelChoice {
        ModelChoice {
            id: id.into(),
            provider: provider.into(),
            display_name: id.into(),
            capabilities,
            support_efforts: vec![ReasoningEffort::Low, ReasoningEffort::High],
            tool_support: CapabilityEvidence::Supported,
        }
    }

    #[test]
    fn filters_by_provider_and_search_without_losing_the_current_model() {
        let state = ModelPickerState::new(
            vec![
                model(
                    "openrouter/a",
                    "openrouter",
                    vec![ModelCapability::Thinking],
                ),
                model("opencode/b", "opencode", vec![]),
            ],
            "opencode/b",
            None,
        );
        assert_eq!(state.selected_model().unwrap().id, "opencode/b");
        assert_eq!(state.providers()[0], "All");
        assert_eq!(state.filtered_indices(), vec![0, 1]);
    }

    #[test]
    fn always_thinking_does_not_offer_off() {
        let choice = model(
            "openrouter/a",
            "openrouter",
            vec![ModelCapability::AlwaysThinking],
        );
        assert_eq!(
            choice.effort_options(),
            vec![Some(ReasoningEffort::Low), Some(ReasoningEffort::High)]
        );
    }

    #[test]
    fn current_model_is_visible_when_it_starts_below_the_first_page() {
        let models = (0..12)
            .map(|index| model(&format!("provider/model-{index:02}"), "provider", vec![]))
            .collect();
        let picker = ModelPickerState::new(models, "provider/model-10", None);

        let (visible, _) = picker.visible_indices(8);
        assert!(visible.iter().any(|index| picker.is_selected_model(*index)));
        assert_eq!(
            picker.selected_model().map(|model| model.id.as_str()),
            Some("provider/model-10")
        );
    }

    #[test]
    fn refresh_keeps_filter_search_effort_and_nearest_highlight() {
        let mut picker = ModelPickerState::with_provider_names(
            vec![
                model("provider/first", "provider", vec![]),
                model("provider/target", "provider", vec![]),
                model("provider/last", "provider", vec![]),
            ],
            vec!["provider".to_string()],
            "provider/target",
            Some(ReasoningEffort::High),
        );
        picker.next_provider();
        picker.search_push('p');
        picker.selected = 1;
        picker.sync_effort();

        picker.replace_models(
            vec![
                model("provider/first", "provider", vec![]),
                model("provider/last", "provider", vec![]),
            ],
            vec!["provider".to_string()],
        );

        assert_eq!(picker.search(), "p");
        assert_eq!(picker.provider_index(), 1);
        assert_eq!(
            picker.selected_model().map(|model| model.id.as_str()),
            Some("provider/last")
        );
        assert_eq!(picker.selected_effort(), Some(ReasoningEffort::High));
    }

    #[test]
    fn unknown_tool_support_stays_visible_but_cannot_be_selected() {
        let mut choice = model("provider/unknown", "provider", vec![]);
        choice.tool_support = CapabilityEvidence::Unknown;
        let picker = ModelPickerState::new(vec![choice], "", None);

        let error = picker
            .selection_result(false)
            .expect_err("unknown support is gated");

        assert!(error.reason.contains("supports_tools = true"));
        assert_eq!(error.id, "provider/unknown");
    }

    #[test]
    fn unverified_reasoning_facts_do_not_create_picker_controls() {
        let descriptor = ModelDescriptor {
            id: "provider/model".to_string(),
            provider: "provider".to_string(),
            wire_model: "model".to_string(),
            capabilities: vec![ModelCapability::Thinking],
            support_efforts: vec![ReasoningEffort::High],
            ..Default::default()
        };

        let choice = ModelChoice::from_descriptor(&descriptor);

        assert_eq!(choice.effort_options(), vec![None]);
    }
}
