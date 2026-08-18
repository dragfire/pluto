//! Session selection state for the `/resume` overlay.
//!
//! Deliberately a UI-local type pair rather than a re-export of the engine's
//! `SessionSummary`: `ui/` renders and reduces, and the engine summary becomes
//! a `SessionChoice` at the runtime boundary (in the effect executor), exactly
//! as `AgentChoice` is flattened from the engine catalog elsewhere.

use crate::ui::filter_list::{FilterList, FilterRow};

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

/// Search-and-select over past sessions.
///
/// Shaped like `AgentPickerState` — the same search-as-you-type and
/// Up/Down-over-a-filtered-list interaction, since that is the exact modal the
/// `/resume` command promises. Sessions are listed most-recently-active first
/// (the engine already orders them) and the currently open one is marked so a
/// user can tell a recollect from a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPickerState {
    list: FilterList<SessionChoice>,
    /// The session this runtime is already bound to, marked in the list. Picker
    /// state rather than row state: the same row is "current" only relative to
    /// the running session.
    current_id: Option<String>,
}

impl FilterRow for SessionChoice {
    fn matches(&self, query: &str) -> bool {
        self.id.to_ascii_lowercase().contains(query)
            || self.opening_prompt.to_ascii_lowercase().contains(query)
            // Searchable because the workspace is shown: with several checkouts
            // of one project in the list, narrowing to one of them is the reason
            // a person reads the column at all.
            || self
                .elsewhere
                .as_ref()
                .is_some_and(|workspace| workspace.to_ascii_lowercase().contains(query))
    }
}

impl SessionPickerState {
    pub fn new(sessions: Vec<SessionChoice>, current_id: Option<String>) -> Self {
        let selected = current_id
            .as_ref()
            .and_then(|current| sessions.iter().position(|session| session.id == *current))
            // Nothing matches the current id — a list whose answered session is
            // not reported as one of them, or an empty list.
            .unwrap_or(0);
        Self {
            list: FilterList::new(sessions, selected),
            current_id,
        }
    }

    pub fn sessions(&self) -> &[SessionChoice] {
        self.list.items()
    }

    pub fn current_id(&self) -> Option<&str> {
        self.current_id.as_deref()
    }

    pub fn search(&self) -> &str {
        self.list.search()
    }

    pub fn selected_session(&self) -> Option<&SessionChoice> {
        self.list.selected_item()
    }

    pub fn is_selected_session(&self, index: usize) -> bool {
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

    /// The id to resume, or `None` when the filter matched nothing.
    pub fn selection(&self) -> Option<String> {
        self.selected_session().map(|session| session.id.clone())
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
