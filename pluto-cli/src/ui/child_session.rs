//! Transient state for the full child session view.
//!
//! The viewed child is the screen's subagent selection, so this holds only the
//! viewport. The layout pass reports the body's shape after each frame, which
//! keeps scrolling exact without the key handler knowing the terminal size.

/// Rows moved by `PageUp` and `PageDown`.
pub const PAGE_ROWS: usize = 10;

/// The shape of one rendered body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChildSessionBody {
    /// The top row that shows the newest output.
    pub max_top: usize,
    /// Each cemented item's id and first row, oldest first.
    pub item_starts: Vec<(u64, usize)>,
}

impl ChildSessionBody {
    fn start_of(&self, item: u64) -> Option<usize> {
        self.item_starts
            .iter()
            .find(|(id, _)| *id == item)
            .map(|(_, start)| *start)
    }
}

/// A scrolled viewport is anchored to a row of a retained item. Output appended
/// below and items evicted above MUST NOT move what the reader is looking at.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Viewport {
    #[default]
    FollowNewest,
    Anchored {
        /// `None` anchors to the rows above every cemented item.
        item: Option<u64>,
        /// Rows below that item's first row; may reach into later rows.
        offset: usize,
    },
    /// Rows above the newest output's top row, for a body whose items were
    /// all replaced. The next frame rebinds it to an item.
    AboveNewest { rows: usize },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChildSessionState {
    viewport: Viewport,
    /// The body of the last rendered frame.
    body: ChildSessionBody,
    return_to_picker: bool,
}

impl ChildSessionState {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn from_subagent_picker() -> Self {
        Self {
            return_to_picker: true,
            ..Self::default()
        }
    }

    pub(crate) fn returns_to_subagent_picker(&self) -> bool {
        self.return_to_picker
    }

    /// The first row of `body` to show.
    pub fn top(&self, body: &ChildSessionBody) -> usize {
        match self.viewport {
            Viewport::FollowNewest => body.max_top,
            Viewport::AboveNewest { rows } => body.max_top.saturating_sub(rows),
            Viewport::Anchored { item: None, offset } => offset.min(body.max_top),
            Viewport::Anchored {
                item: Some(item),
                offset,
            } => match body.start_of(item) {
                Some(start) => start.saturating_add(offset).min(body.max_top),
                // Ids only grow, so a missing older id was evicted.
                None if body.item_starts.first().is_some_and(|(id, _)| *id > item) => 0,
                None => body.max_top,
            },
        }
    }

    pub fn follows_newest(&self) -> bool {
        self.viewport == Viewport::FollowNewest
    }

    pub fn scroll_older(&mut self, rows: usize) {
        let top = self.top(&self.body).saturating_sub(rows);
        self.anchor(top);
    }

    pub fn scroll_newer(&mut self, rows: usize) {
        if !self.follows_newest() {
            let top = self.top(&self.body).saturating_add(rows);
            self.anchor(top);
        }
    }

    pub fn follow_newest(&mut self) {
        self.viewport = Viewport::FollowNewest;
    }

    /// Hold the current distance from the newest output until the next frame.
    pub fn keep_distance_from_newest(&mut self) {
        if !self.follows_newest() {
            let rows = self.body.max_top.saturating_sub(self.top(&self.body));
            self.viewport = Viewport::AboveNewest { rows };
        }
    }

    /// Put `item`'s first row at the top, as far as the body allows.
    pub fn show_item(&mut self, item: u64) {
        self.viewport = Viewport::Anchored {
            item: Some(item),
            offset: 0,
        };
    }

    /// Record the last frame's body and rebind the anchor to the item now
    /// holding its top row, so live rows that later cement keep their place.
    /// An anchor at or past the newest output resumes following it.
    pub fn observe_body(&mut self, body: ChildSessionBody) {
        let top = self.top(&body);
        self.body = body;
        if !self.follows_newest() {
            self.anchor(top);
        }
    }

    fn anchor(&mut self, top: usize) {
        if top >= self.body.max_top {
            self.viewport = Viewport::FollowNewest;
            return;
        }
        let item = self
            .body
            .item_starts
            .iter()
            .rev()
            .find(|(_, start)| *start <= top);
        self.viewport = match item {
            Some((id, start)) => Viewport::Anchored {
                item: Some(*id),
                offset: top - start,
            },
            None => Viewport::Anchored {
                item: None,
                offset: top,
            },
        };
    }
}

#[cfg(test)]
mod tests {
    use super::{ChildSessionBody, ChildSessionState};

    /// One row per item, ids `first..first + count`, under `prefix` rows.
    fn body(first: u64, count: usize, prefix: usize, rows: usize) -> ChildSessionBody {
        ChildSessionBody {
            max_top: (prefix + count).saturating_sub(rows),
            item_starts: (0..count)
                .map(|index| (first + index as u64, prefix + index))
                .collect(),
        }
    }

    #[test]
    fn scrolling_saturates_at_the_oldest_row_and_resumes_following_at_the_newest() {
        let mut state = ChildSessionState::new();
        let frame = body(1, 8, 0, 5);
        state.observe_body(frame.clone());
        state.scroll_older(2);
        state.scroll_older(2);
        assert_eq!(state.top(&frame), 0);
        state.scroll_newer(1);
        assert_eq!(state.top(&frame), 1);
        state.scroll_newer(2);
        assert!(state.follows_newest());
    }

    #[test]
    fn growth_below_an_anchored_viewport_keeps_its_top_row() {
        let mut state = ChildSessionState::new();
        state.observe_body(body(1, 13, 0, 5));
        state.scroll_older(3);
        let grown = body(1, 17, 0, 5);
        state.observe_body(grown.clone());
        assert_eq!(state.top(&grown), 5);
        assert!(!state.follows_newest());
    }

    #[test]
    fn eviction_above_an_anchored_viewport_keeps_its_item() {
        let mut state = ChildSessionState::new();
        let full = body(1, 20, 1, 5);
        state.observe_body(full.clone());
        state.scroll_older(6);
        assert_eq!(state.top(&full), 10);
        let evicted = body(3, 20, 1, 5);
        state.observe_body(evicted.clone());
        assert_eq!(state.top(&evicted), 8, "item 10 moved up two rows");
    }

    #[test]
    fn an_anchor_whose_item_was_evicted_shows_the_oldest_retained_row() {
        let mut state = ChildSessionState::new();
        let full = body(1, 20, 0, 5);
        state.observe_body(full.clone());
        state.scroll_older(14);
        assert_eq!(state.top(&full), 1);
        assert_eq!(state.top(&body(5, 20, 0, 5)), 0);
    }

    #[test]
    fn live_rows_that_cement_keep_their_place_after_the_item_above_is_evicted() {
        let mut state = ChildSessionState::new();
        // Ten items, then six live rows.
        let live = ChildSessionBody {
            max_top: 14,
            ..body(1, 10, 0, 2)
        };
        state.observe_body(live.clone());
        state.scroll_older(2);
        assert_eq!(state.top(&live), 12);
        let cemented = body(1, 16, 0, 2);
        state.observe_body(cemented.clone());
        assert_eq!(state.top(&cemented), 12);
        let evicted = body(11, 16, 0, 2);
        state.observe_body(evicted.clone());
        assert_eq!(state.top(&evicted), 2, "item 13 moved up ten rows");
    }

    #[test]
    fn a_shorter_frame_than_the_anchor_resumes_following() {
        let mut state = ChildSessionState::new();
        state.observe_body(body(1, 13, 0, 5));
        state.scroll_older(2);
        state.observe_body(body(1, 6, 0, 5));
        assert!(state.follows_newest());
    }
}
