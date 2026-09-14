//! The scroll-and-filter core shared by the `/agent`, `/resume`, and
//! `/permissions` pickers.
//!
//! Those three overlays each carried their own copy of the same six methods —
//! `search_push`, `search_pop`, `move_selection`, `reset_selection`,
//! `visible_indices`, and the selected-row lookups — identical character for
//! character, differing only in the type of row and in what the filter reads
//! from it. Three copies of the paging arithmetic is three places for an
//! off-by-one, and each carried its own tests for the same edges.
//!
//! `ModelPickerState` deliberately does **not** use this. Its filter is scoped
//! by the selected provider tab as well as the query, so its predicate depends
//! on picker state rather than on the row, and threading that through here
//! would cost more in generic machinery than the duplication does. It keeps its
//! own copy until a second two-axis picker justifies the abstraction.

/// A row that a typed query can narrow.
pub trait FilterRow {
    /// Whether this row survives `query`, which is **already lowercased** —
    /// lowercasing it per row was the shape of the original copies and turned
    /// one allocation per keystroke into one per row per keystroke.
    fn matches(&self, query: &str) -> bool;
}

/// How many rows a picker shows before scrolling. Shared so the overlays occupy
/// the same amount of the live region as each other.
pub const PAGE: usize = 8;

/// Rows, the typed filter over them, and where the selection sits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterList<T> {
    items: Vec<T>,
    selected: usize,
    scroll: usize,
    search: String,
}

impl<T: FilterRow> FilterList<T> {
    /// Open with `selected` highlighted and scrolled into view. A picker that
    /// opens without showing its current selection reads as having lost it.
    pub fn new(items: Vec<T>, selected: usize) -> Self {
        Self {
            items,
            selected,
            scroll: selected.saturating_sub(PAGE - 1),
            search: String::new(),
        }
    }

    pub fn items(&self) -> &[T] {
        &self.items
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn search(&self) -> &str {
        &self.search
    }

    pub fn filtered_indices(&self) -> Vec<usize> {
        let query = self.search.to_ascii_lowercase();
        self.items
            .iter()
            .enumerate()
            .filter(|(_, item)| query.is_empty() || item.matches(&query))
            .map(|(index, _)| index)
            .collect()
    }

    /// The window of rows to draw, plus how many matched but did not fit.
    pub fn visible_indices(&self, limit: usize) -> (Vec<usize>, usize) {
        let filtered = self.filtered_indices();
        let start = self.scroll.min(filtered.len());
        let end = (start + limit).min(filtered.len());
        (
            filtered[start..end].to_vec(),
            filtered.len().saturating_sub(end),
        )
    }

    pub fn selected_item(&self) -> Option<&T> {
        self.filtered_indices()
            .get(self.selected)
            .and_then(|index| self.items.get(*index))
    }

    /// Whether `index` — an index into [`items`](Self::items), not into the
    /// filtered view — is the highlighted row.
    pub fn is_selected(&self, index: usize) -> bool {
        self.filtered_indices().get(self.selected) == Some(&index)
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

    /// Drop the first row satisfying `doomed`, keeping the selection in range.
    pub fn remove(&mut self, doomed: impl Fn(&T) -> bool) {
        let Some(index) = self.items.iter().position(doomed) else {
            return;
        };
        self.items.remove(index);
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

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Row(&'static str);

    impl FilterRow for Row {
        fn matches(&self, query: &str) -> bool {
            self.0.to_ascii_lowercase().contains(query)
        }
    }

    fn list() -> FilterList<Row> {
        FilterList::new(
            (0..20)
                .map(|index| {
                    Row(Box::leak(
                        format!("row {index}{}", if index % 2 == 0 { " even" } else { "" })
                            .into_boxed_str(),
                    ))
                })
                .collect(),
            0,
        )
    }

    #[test]
    fn the_window_reports_what_matched_but_did_not_fit() {
        let list = list();
        let (visible, remaining) = list.visible_indices(PAGE);
        assert_eq!(visible.len(), PAGE);
        assert_eq!(remaining, 20 - PAGE);
    }

    /// The selection stays on screen when it walks past the bottom. This is the
    /// arithmetic every picker would otherwise carry its own copy of.
    #[test]
    fn scrolling_follows_the_selection_past_the_page_boundary() {
        let mut list = list();
        list.move_selection(PAGE as isize);
        let (visible, _) = list.visible_indices(PAGE);
        assert!(
            visible.contains(&PAGE),
            "the selected row must be inside the drawn window: {visible:?}"
        );
        assert_eq!(list.selected_item(), Some(&Row("row 8 even")));
    }

    #[test]
    fn the_selection_clamps_at_both_ends_rather_than_wrapping() {
        let mut list = list();
        list.move_selection(-1);
        assert_eq!(list.selected_item(), Some(&Row("row 0 even")));
        list.move_selection(1_000);
        assert_eq!(list.selected_item(), Some(&Row("row 19")));
    }

    #[test]
    fn filtering_narrows_the_rows_and_pulls_the_selection_back_into_range() {
        let mut list = list();
        list.move_selection(19);
        for character in "even".chars() {
            list.search_push(character);
        }
        assert_eq!(list.filtered_indices().len(), 10);
        assert!(
            list.selected_item().is_some(),
            "a selection past the filtered end must be clamped, not dangling"
        );
        list.search_pop();
        assert_eq!(list.search(), "eve");
    }

    #[test]
    fn a_filter_matching_nothing_selects_nothing_and_navigation_is_inert() {
        let mut list = list();
        for character in "zzz".chars() {
            list.search_push(character);
        }
        assert!(list.filtered_indices().is_empty());
        assert_eq!(list.selected_item(), None);
        list.move_selection(1);
        assert_eq!(list.selected_item(), None);
    }

    #[test]
    fn control_characters_never_reach_the_query() {
        let mut list = list();
        list.search_push('\u{7}');
        assert_eq!(list.search(), "");
    }

    #[test]
    fn removing_a_row_keeps_the_selection_in_range() {
        let mut list = FilterList::new(vec![Row("a"), Row("b")], 1);
        list.remove(|row| row.0 == "b");
        assert_eq!(list.items().len(), 1);
        assert_eq!(list.selected_item(), Some(&Row("a")));
    }
}
