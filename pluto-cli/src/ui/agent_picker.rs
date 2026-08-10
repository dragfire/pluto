//! Agent selection state for the `/agent` overlay.
//!
//! Deliberately a UI-local type rather than a re-export of the engine's
//! `AgentDefinition`: `ui/` renders and reduces, and giving it a catalog type
//! would put engine loading concerns behind every golden test.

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

/// How many rows the picker shows before scrolling. Matches the model picker so
/// the two overlays occupy the same amount of the live region.
const PAGE: usize = 8;

/// Search-and-select over the agent catalog.
///
/// Simpler than `ModelPickerState` on purpose: agents have no provider tabs and
/// no reasoning-effort axis, so `Tab`, `BackTab`, `Left`, and `Right` are inert
/// here rather than doing something invented to fill them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPickerState {
    agents: Vec<AgentChoice>,
    selected: usize,
    scroll: usize,
    search: String,
}

impl AgentPickerState {
    pub fn new(agents: Vec<AgentChoice>, current: &str) -> Self {
        let selected = agents
            .iter()
            .position(|agent| agent.name == current)
            .unwrap_or(0);
        Self {
            agents,
            selected,
            // Open with the active agent on screen even when it sits below the
            // first page; opening a picker that does not show the current
            // selection reads as having lost it.
            scroll: selected.saturating_sub(PAGE - 1),
            search: String::new(),
        }
    }

    pub fn agents(&self) -> &[AgentChoice] {
        &self.agents
    }

    pub fn search(&self) -> &str {
        &self.search
    }

    pub fn selected_agent(&self) -> Option<&AgentChoice> {
        self.filtered_indices()
            .get(self.selected)
            .and_then(|index| self.agents.get(*index))
    }

    pub fn is_selected_agent(&self, index: usize) -> bool {
        self.filtered_indices().get(self.selected) == Some(&index)
    }

    pub fn filtered_indices(&self) -> Vec<usize> {
        let query = self.search.to_ascii_lowercase();
        self.agents
            .iter()
            .enumerate()
            .filter(|(_, agent)| {
                query.is_empty()
                    || agent.name.to_ascii_lowercase().contains(&query)
                    || agent
                        .description
                        .as_deref()
                        .is_some_and(|text| text.to_ascii_lowercase().contains(&query))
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
        if self.selected >= self.scroll + PAGE {
            self.scroll = self.selected - (PAGE - 1);
        }
    }

    /// The name to switch to, or `None` when the filter matched nothing.
    pub fn selection(&self) -> Option<String> {
        self.selected_agent().map(|agent| agent.name.clone())
    }

    fn reset_selection(&mut self) {
        let count = self.filtered_indices().len();
        self.selected = self.selected.min(count.saturating_sub(1));
        self.scroll = self.selected.saturating_sub(PAGE - 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
