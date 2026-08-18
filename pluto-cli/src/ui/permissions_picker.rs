//! Grant listing and revocation state for the `/permissions` overlay.
//!
//! A UI-local type pair rather than a re-export of the engine's `StoredGrant`,
//! for the same reason [`crate::ui::session_picker`] is not a re-export of
//! `SessionSummary`: `ui/` renders and reduces, and the engine type is
//! flattened into a [`GrantChoice`] at the runtime boundary.
//!
//! Revocation rather than selection is what this overlay is for. A workspace
//! grant lasts eight hours and survives restarts, so it has to be possible to
//! end one early — a durable approval with no way back is a worse default than
//! prompting every time.

/// One live grant, flattened for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantChoice {
    /// The store's row id, rendered opaque and passed back untouched.
    ///
    /// A `String` because `ui/` has no business constructing an engine
    /// `GrantId`; the runtime boundary parses it back on the way out. Carrying
    /// the row id rather than a list position is deliberate — a revocation
    /// aimed at "the third row" would hit the wrong grant the moment the list
    /// was filtered or reloaded.
    pub id: String,
    pub tool: String,
    /// What the grant covers, already rendered — `cargo test` for an argv
    /// prefix, the whole command for an exact one.
    pub covers: String,
    /// Whether `covers` is a prefix (and so covers more than it shows) or an
    /// exact command. The user cannot judge the blast radius without this.
    pub prefix: bool,
    /// Why approval was needed — but only when that changes what the row
    /// means. `None` is the routine case.
    ///
    /// Most grants exist because no sandbox runner is configured, so spelling
    /// that out on every row would repeat one constant string down the whole
    /// list, crowd out the expiry, and bury the rows that are genuinely
    /// different. The typed reason lives in the engine; deciding which of them
    /// is worth a label is the display boundary's job, so this arrives already
    /// resolved.
    pub reason: Option<String>,
    /// How much longer the grant lives, as display text.
    pub expires_in: String,
}

impl GrantChoice {
    pub fn new(
        id: impl Into<String>,
        tool: impl Into<String>,
        covers: impl Into<String>,
        prefix: bool,
        reason: Option<String>,
        expires_in: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            tool: tool.into(),
            covers: covers.into(),
            prefix,
            reason,
            expires_in: expires_in.into(),
        }
    }

    /// The row's description, with the trailing marker that says a prefix
    /// grant also covers everything after it.
    pub fn summary(&self) -> String {
        if self.prefix {
            format!("{} {} …", self.tool, self.covers)
        } else {
            format!("{} {}", self.tool, self.covers)
        }
    }
}

/// Matches the other pickers so the overlay occupies the same amount of the
/// live region as its siblings.
const PAGE: usize = 8;

/// Search-and-revoke over this workspace's persisted grants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionsPickerState {
    grants: Vec<GrantChoice>,
    selected: usize,
    scroll: usize,
    search: String,
}

impl PermissionsPickerState {
    pub fn new(grants: Vec<GrantChoice>) -> Self {
        Self {
            grants,
            selected: 0,
            scroll: 0,
            search: String::new(),
        }
    }

    pub fn grants(&self) -> &[GrantChoice] {
        &self.grants
    }

    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }

    pub fn search(&self) -> &str {
        &self.search
    }

    pub fn selected_grant(&self) -> Option<&GrantChoice> {
        self.filtered_indices()
            .get(self.selected)
            .and_then(|index| self.grants.get(*index))
    }

    pub fn is_selected_grant(&self, index: usize) -> bool {
        self.filtered_indices().get(self.selected) == Some(&index)
    }

    pub fn filtered_indices(&self) -> Vec<usize> {
        let query = self.search.to_ascii_lowercase();
        self.grants
            .iter()
            .enumerate()
            .filter(|(_, grant)| {
                query.is_empty()
                    || grant.tool.to_ascii_lowercase().contains(&query)
                    || grant.covers.to_ascii_lowercase().contains(&query)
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

    /// The grant id to revoke, or `None` when the filter matched nothing.
    pub fn selection(&self) -> Option<String> {
        self.selected_grant().map(|grant| grant.id.clone())
    }

    /// Drop a revoked grant from the list without reloading.
    ///
    /// Removes by id rather than by the selected position: the selection can
    /// have moved between the keystroke and the store's answer, and revoking
    /// row three must not delete whatever row three has since become.
    pub fn remove(&mut self, id: &str) {
        self.grants.retain(|grant| grant.id != id);
        self.reset_selection();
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

    fn grants() -> Vec<GrantChoice> {
        vec![
            GrantChoice::new("1", "bash", "cargo test", true, None, "7h 58m"),
            GrantChoice::new("2", "bash", "npm run build", true, None, "3h 01m"),
            GrantChoice::new(
                "3",
                "bash",
                "cargo test && ./deploy.sh",
                false,
                Some("the model asked to bypass the sandbox".to_string()),
                "12m",
            ),
        ]
    }

    #[test]
    fn the_picker_opens_on_the_first_grant() {
        let picker = PermissionsPickerState::new(grants());
        assert_eq!(picker.selection().as_deref(), Some("1"));
    }

    #[test]
    fn an_empty_list_selects_nothing_rather_than_panicking() {
        let picker = PermissionsPickerState::new(Vec::new());
        assert!(picker.is_empty());
        assert!(picker.selection().is_none());
    }

    #[test]
    fn search_matches_the_tool_and_what_the_grant_covers() {
        let mut picker = PermissionsPickerState::new(grants());
        for character in "npm".chars() {
            picker.search_push(character);
        }
        assert_eq!(picker.filtered_indices(), vec![1]);
        assert_eq!(picker.selection().as_deref(), Some("2"));
    }

    #[test]
    fn a_filter_matching_nothing_revokes_nothing() {
        let mut picker = PermissionsPickerState::new(grants());
        for character in "zzz".chars() {
            picker.search_push(character);
        }
        assert!(picker.selection().is_none());
    }

    /// A prefix grant covers more than it shows, and the row has to say so —
    /// `cargo test` also authorizes `cargo test --release`.
    #[test]
    fn a_prefix_grant_is_marked_and_an_exact_one_is_not() {
        let listed = grants();
        assert_eq!(listed[0].summary(), "bash cargo test …");
        assert_eq!(listed[2].summary(), "bash cargo test && ./deploy.sh");
    }

    /// Removal is by id, so a selection that moved between the keystroke and
    /// the store's answer cannot delete the wrong grant.
    #[test]
    fn removal_takes_the_named_grant_not_the_selected_row() {
        let mut picker = PermissionsPickerState::new(grants());
        picker.move_selection(2);
        assert_eq!(picker.selection().as_deref(), Some("3"));

        picker.remove("1");

        assert_eq!(picker.grants().len(), 2);
        assert!(picker.grants().iter().all(|grant| grant.id != "1"));
        assert!(picker.grants().iter().any(|grant| grant.id == "3"));
    }

    #[test]
    fn removing_the_last_grant_leaves_an_empty_list_with_no_selection() {
        let mut picker = PermissionsPickerState::new(vec![grants()[0].clone()]);
        picker.remove("1");
        assert!(picker.is_empty());
        assert!(picker.selection().is_none());
    }

    #[test]
    fn navigation_is_clamped_to_the_filtered_list() {
        let mut picker = PermissionsPickerState::new(grants());
        picker.move_selection(50);
        assert_eq!(picker.selection().as_deref(), Some("3"));
        picker.move_selection(-50);
        assert_eq!(picker.selection().as_deref(), Some("1"));
    }
}
