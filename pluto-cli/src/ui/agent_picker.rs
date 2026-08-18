//! Agent selection state for the `/agent` overlay.
//!
//! Deliberately a UI-local type rather than a re-export of the engine's
//! `AgentDefinition`: `ui/` renders and reduces, and giving it a catalog type
//! would put engine loading concerns behind every golden test.

use crate::ui::filter_list::{FilterList, FilterRow};

/// One selectable agent, flattened for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentChoice {
    pub name: String,
    /// One-line blurb from the definition, if its author wrote one.
    pub description: Option<String>,
    /// Where it came from — "built-in", "config", "file" — shown so a user with
    /// two similarly named agents can tell which is which.
    pub source: String,
}

impl AgentChoice {
    pub fn new(
        name: impl Into<String>,
        description: Option<String>,
        source: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description,
            source: source.into(),
        }
    }
}

/// Search-and-select over the agent catalog.
///
/// Simpler than `ModelPickerState` on purpose: agents have no provider tabs and
/// no reasoning-effort axis, so `Tab`, `BackTab`, `Left`, and `Right` are inert
/// here rather than doing something invented to fill them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPickerState {
    list: FilterList<AgentChoice>,
}

impl FilterRow for AgentChoice {
    fn matches(&self, query: &str) -> bool {
        self.name.to_ascii_lowercase().contains(query)
            || self
                .description
                .as_deref()
                .is_some_and(|text| text.to_ascii_lowercase().contains(query))
    }
}

impl AgentPickerState {
    pub fn new(agents: Vec<AgentChoice>, current: &str) -> Self {
        let selected = agents
            .iter()
            .position(|agent| agent.name == current)
            .unwrap_or(0);
        Self {
            list: FilterList::new(agents, selected),
        }
    }

    pub fn agents(&self) -> &[AgentChoice] {
        self.list.items()
    }

    pub fn search(&self) -> &str {
        self.list.search()
    }

    pub fn selected_agent(&self) -> Option<&AgentChoice> {
        self.list.selected_item()
    }

    pub fn is_selected_agent(&self, index: usize) -> bool {
        self.list.is_selected(index)
    }

    pub fn filtered_indices(&self) -> Vec<usize> {
        self.list.filtered_indices()
    }

    pub fn visible_indices(&self, limit: usize) -> (Vec<usize>, usize) {
        self.list.visible_indices(limit)
    }

    pub fn search_push(&mut self, character: char) {
        self.list.search_push(character);
    }

    pub fn search_pop(&mut self) {
        self.list.search_pop();
    }

    pub fn move_selection(&mut self, delta: isize) {
        self.list.move_selection(delta);
    }

    /// The name to switch to, or `None` when the filter matched nothing.
    pub fn selection(&self) -> Option<String> {
        self.selected_agent().map(|agent| agent.name.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::filter_list::PAGE;

    fn choices() -> Vec<AgentChoice> {
        vec![
            AgentChoice::new("build", Some("Full-access coding agent".into()), "built-in"),
            AgentChoice::new("plan", Some("Read-only planning agent".into()), "built-in"),
            AgentChoice::new("reviewer", Some("Reviews a diff".into()), "file"),
        ]
    }

    #[test]
    fn the_picker_opens_on_the_active_agent() {
        let picker = AgentPickerState::new(choices(), "reviewer");
        assert_eq!(picker.selection().as_deref(), Some("reviewer"));
    }

    #[test]
    fn an_unknown_active_agent_falls_back_to_the_first_entry() {
        let picker = AgentPickerState::new(choices(), "ghost");
        assert_eq!(picker.selection().as_deref(), Some("build"));
    }

    #[test]
    fn search_matches_the_name_and_the_description() {
        let mut picker = AgentPickerState::new(choices(), "build");
        picker.search_push('r');
        picker.search_push('e');
        picker.search_push('v');
        assert_eq!(picker.filtered_indices().len(), 1);
        assert_eq!(picker.selection().as_deref(), Some("reviewer"));

        picker.search_pop();
        picker.search_pop();
        picker.search_pop();
        // "read-only" in plan's description, plus "reviewer".
        assert_eq!(picker.filtered_indices().len(), 3);
    }

    #[test]
    fn a_filter_matching_nothing_selects_nothing_rather_than_the_wrong_agent() {
        let mut picker = AgentPickerState::new(choices(), "build");
        for character in "zzz".chars() {
            picker.search_push(character);
        }
        assert!(picker.selection().is_none());
    }

    #[test]
    fn selection_is_clamped_to_the_filtered_list() {
        let mut picker = AgentPickerState::new(choices(), "build");
        picker.move_selection(50);
        assert_eq!(picker.selection().as_deref(), Some("reviewer"));
        picker.move_selection(-50);
        assert_eq!(picker.selection().as_deref(), Some("build"));
    }

    #[test]
    fn the_active_agent_is_visible_when_it_starts_below_the_first_page() {
        let agents = (0..12)
            .map(|index| AgentChoice::new(format!("agent-{index:02}"), None, "file"))
            .collect();
        let picker = AgentPickerState::new(agents, "agent-10");

        let (visible, _) = picker.visible_indices(PAGE);
        assert!(visible.iter().any(|index| picker.is_selected_agent(*index)));
    }
}
