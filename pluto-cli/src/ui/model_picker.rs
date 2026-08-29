use std::collections::BTreeSet;

use pluto_engine::config::{ModelCapability, ModelDescriptor, ReasoningEffort};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    pub id: String,
    pub provider: String,
    pub display_name: String,
    pub capabilities: Vec<ModelCapability>,
    pub support_efforts: Vec<ReasoningEffort>,
}

impl ModelChoice {
    pub fn from_descriptor(descriptor: &ModelDescriptor) -> Self {
        Self {
            id: descriptor.id.clone(),
            provider: descriptor.provider.clone(),
            display_name: descriptor
                .display_name
                .clone()
                .unwrap_or_else(|| descriptor.wire_model.clone()),
            capabilities: descriptor.capabilities.clone(),
            support_efforts: descriptor.support_efforts.clone(),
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
        let levels = if self.support_efforts.is_empty() {
            ReasoningEffort::ALL.to_vec()
        } else {
            self.support_efforts.clone()
        };
        options.extend(levels.into_iter().map(Some));
        options
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSelection {
    pub id: String,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub persist: bool,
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
}

impl ModelPickerState {
    pub fn new(
        models: Vec<ModelChoice>,
        current_model: &str,
        current_effort: Option<ReasoningEffort>,
    ) -> Self {
        let mut providers = BTreeSet::new();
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
        self.selected_model().map(|model| ModelSelection {
            id: model.id.clone(),
            reasoning_effort: self.selected_effort(),
            persist,
        })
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
}
