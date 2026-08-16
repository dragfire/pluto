//! Session selection state for the `/resume` overlay.
//!
//! Deliberately a UI-local type pair rather than a re-export of the engine's
//! `SessionSummary`: `ui/` renders and reduces, and the engine summary becomes
//! a `SessionChoice` at the runtime boundary (in the effect executor), exactly
//! as `AgentChoice` is flattened from the engine catalog elsewhere.

/// One resumable past session, flattened for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionChoice {
    pub id: String,
    /// The session's opening request — what a person recognises the session by.
    pub opening_prompt: String,
    /// How many messages the session recorded, shown so an empty session reads
    /// as one row among many rather than a plausible-looking prompt.
    pub messages: usize,
    /// Where the session ran, as display text, when it was recorded there and
    /// that is somewhere other than this process's own workspace. `None` covers
    /// both "ran here" and "ran before sessions were bound to a workspace" —
    /// neither is worth a label, and the store cannot tell the second from a
    /// mismatch anyway.
    ///
    /// A `String` rather than the engine's `WorkspaceKey` for the same reason
    /// this whole type is not a re-export of `SessionSummary`: comparing and
    /// shortening the path is the runtime boundary's job, and `ui/` only
    /// renders what it is handed.
    pub elsewhere: Option<String>,
}

impl SessionChoice {
    #[allow(clippy::new_without_default)]
    pub fn new(id: impl Into<String>, opening_prompt: impl Into<String>, messages: usize) -> Self {
        Self {
            id: id.into(),
            opening_prompt: opening_prompt.into(),
            messages,
            elsewhere: None,
        }
    }

    /// Marks the session as belonging to another workspace, labelled `where`.
    pub fn from_elsewhere(mut self, r#where: impl Into<String>) -> Self {
        self.elsewhere = Some(r#where.into());
        self
    }
}

/// How many rows the picker shows before scrolling. Matches the agent and
/// model pickers so the resume overlay occupies the same amount of the live
/// region as its siblings.
const PAGE: usize = 8;

/// Search-and-select over past sessions.
///
/// Shaped like `AgentPickerState` — the same search-as-you-type and
/// Up/Down-over-a-filtered-list interaction, since that is the exact modal the
/// `/resume` command promises. Sessions are listed most-recently-active first
/// (the engine already orders them) and the currently open one is marked so a
/// user can tell a recollect from a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPickerState {
    sessions: Vec<SessionChoice>,
    /// The session this runtime is currently bound to, marked in the list and
    /// reselected on open.
    current_id: Option<String>,
    selected: usize,
    scroll: usize,
    search: String,
}

impl SessionPickerState {
    pub fn new(sessions: Vec<SessionChoice>, current_id: Option<String>) -> Self {
        let (selected, scroll) = current_id
            .as_ref()
            .and_then(|current| {
                sessions
                    .iter()
                    .position(|session| session.id == *current)
                    .map(|selected| (selected, selected.saturating_sub(PAGE - 1)))
            })
            // Nothing matches the current id — a list whose answered session
            // is not reported as one of them, or an empty list.
            .unwrap_or((0, 0));
        Self {
            sessions,
            current_id,
            selected,
            scroll,
            search: String::new(),
        }
    }

    pub fn sessions(&self) -> &[SessionChoice] {
        &self.sessions
    }

    pub fn current_id(&self) -> Option<&str> {
        self.current_id.as_deref()
    }

    pub fn search(&self) -> &str {
        &self.search
    }

    pub fn selected_session(&self) -> Option<&SessionChoice> {
        self.filtered_indices()
            .get(self.selected)
            .and_then(|index| self.sessions.get(*index))
    }

    pub fn is_selected_session(&self, index: usize) -> bool {
        self.filtered_indices().get(self.selected) == Some(&index)
    }

    pub fn filtered_indices(&self) -> Vec<usize> {
        let query = self.search.to_ascii_lowercase();
        self.sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| {
                query.is_empty()
                    || session.id.to_ascii_lowercase().contains(&query)
                    || session.opening_prompt.to_ascii_lowercase().contains(&query)
                    // Searchable because the workspace is shown: with several
                    // checkouts of one project in the list, narrowing to one of
                    // them is the reason a person reads the column at all.
                    || session
                        .elsewhere
                        .as_ref()
                        .is_some_and(|workspace| workspace.to_ascii_lowercase().contains(&query))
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

    /// The id to resume, or `None` when the filter matched nothing.
    pub fn selection(&self) -> Option<String> {
        self.selected_session().map(|session| session.id.clone())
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

    fn sessions() -> Vec<SessionChoice> {
        vec![
            SessionChoice::new("s-1", "fix the build", 12),
            SessionChoice::new("s-2", "review the pluto diff", 3),
            SessionChoice::new("s-3", "add a resume command", 5),
        ]
    }

    #[test]
    fn the_picker_opens_on_the_current_session_when_it_is_listed() {
        let picker = SessionPickerState::new(sessions(), Some("s-2".to_string()));
        assert_eq!(picker.current_id(), Some("s-2"));
        assert_eq!(picker.selection().as_deref(), Some("s-2"));
    }

    #[test]
    fn an_unlisted_current_id_falls_back_to_the_first_entry() {
        let picker = SessionPickerState::new(sessions(), Some("ghost".to_string()));
        assert_eq!(picker.selection().as_deref(), Some("s-1"));
    }

    #[test]
    fn search_matches_the_id_and_the_opening_prompt() {
        let mut picker = SessionPickerState::new(sessions(), None);
        for character in "resume".chars() {
            picker.search_push(character);
        }
        assert_eq!(picker.filtered_indices(), vec![2]);
        assert_eq!(picker.selection().as_deref(), Some("s-3"));

        // Clear "resume" back to an empty search, then "build" matches s-1's
        // opening prompt ("fix the build") only; reselect lands on it.
        for _ in 0.."resume".len() {
            picker.search_pop();
        }
        assert_eq!(picker.search(), "");
        for character in "build".chars() {
            picker.search_push(character);
        }
        assert_eq!(picker.selection().as_deref(), Some("s-1"));
    }

    #[test]
    fn a_filter_matching_nothing_selects_nothing_rather_than_a_wrong_session() {
        let mut picker = SessionPickerState::new(sessions(), None);
        for character in "zzz".chars() {
            picker.search_push(character);
        }
        assert!(picker.selection().is_none());
    }

    #[test]
    fn a_session_from_this_workspace_carries_no_origin_label() {
        // The common case must stay unlabelled: labelling every row "here"
        // would make the column noise and hide the rows that differ.
        let picker = SessionPickerState::new(sessions(), None);
        assert!(picker.sessions().iter().all(|it| it.elsewhere.is_none()));
    }

    #[test]
    fn search_matches_the_workspace_a_session_came_from() {
        let mut picker = SessionPickerState::new(
            vec![
                SessionChoice::new("s-1", "fix the build", 12),
                SessionChoice::new("s-2", "review the diff", 3)
                    .from_elsewhere("~/dev/worktrees/pluto-feat"),
            ],
            None,
        );
        for character in "worktrees".chars() {
            picker.search_push(character);
        }
        assert_eq!(picker.filtered_indices(), vec![1]);
        assert_eq!(picker.selection().as_deref(), Some("s-2"));
    }

    #[test]
    fn navigation_is_clamped_to_the_filtered_list() {
        let mut picker = SessionPickerState::new(sessions(), None);
        picker.move_selection(50);
        assert_eq!(picker.selection().as_deref(), Some("s-3"));
        picker.move_selection(-50);
        assert_eq!(picker.selection().as_deref(), Some("s-1"));
    }
}
