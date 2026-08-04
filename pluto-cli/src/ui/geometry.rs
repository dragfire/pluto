//! Geometry primitives (UI_FRAMEWORK_PLAN.md, Phase 6). Layout functions
//! produce `Rect`s from `Size` constraints; the input caret and wrapped rows
//! are derived once from a single authoritative layout result.

#![allow(dead_code)] // framework foundation: consumed once the runtime wires phases 8-9
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// A 2D size in terminal cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Size {
    pub width: u16,
    pub height: u16,
}

impl Size {
    pub const fn new(width: u16, height: u16) -> Self {
        Self { width, height }
    }
}

/// A cursor/caret position in terminal cells (column, row), 0-based.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub col: u16,
    pub row: u16,
}

impl Position {
    pub fn new(col: u16, row: u16) -> Self {
        Self { col, row }
    }
}

/// An axis-aligned rectangle in terminal cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Clamp `pos` to the cell range inside this rect.
    pub fn clamp(&self, pos: Position) -> Position {
        let col = pos.col.min(self.width.saturating_sub(1));
        let row = pos.row.min(self.height.saturating_sub(1));
        Position::new(col, row)
    }
}

/// Bottom-aligned main-buffer area occupied by volatile UI rows.
///
/// `area.y` initially honors the shell cursor so startup never overwrites
/// shell output above Pluto. A settled resize rebuild purges the terminal and
/// resets the anchor to the top of the rebuilt screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InlineViewport {
    area: Rect,
    last_screen_size: Size,
    last_cursor: Position,
    anchor_row: u16,
}

impl InlineViewport {
    pub fn new(size: Size, cursor: Position) -> Self {
        let height = size.height.max(1);
        let anchor = cursor.row.min(height - 1);
        Self {
            area: Rect::new(0, anchor, size.width, height.saturating_sub(anchor)),
            last_screen_size: size,
            last_cursor: Position::new(cursor.col.min(size.width.saturating_sub(1)), anchor),
            anchor_row: anchor,
        }
    }

    pub fn area(&self) -> Rect {
        self.area
    }

    pub fn last_cursor(&self) -> Position {
        self.last_cursor
    }

    /// Place the newest `live_rows` at the bottom without moving above the
    /// startup anchor. Returns how many oldest live rows must be clipped.
    pub fn layout(&mut self, size: Size, live_rows: usize) -> usize {
        self.layout_from_anchor(size, live_rows, self.anchor_row)
    }

    /// Rebuild layout after a purge, where row zero is the new anchor.
    pub fn layout_after_purge(&mut self, size: Size, live_rows: usize) -> usize {
        self.anchor_row = 0;
        self.layout_from_anchor(size, live_rows, 0)
    }

    pub fn record_cursor(&mut self, cursor: Position) {
        self.last_cursor = cursor;
    }

    /// Record the geometry left by the pre-existing relative ordinary path.
    pub fn record_relative_layout(
        &mut self,
        size: Size,
        live_rows: usize,
        caret_rows_up: u16,
        caret_column: u16,
    ) {
        let height = size.height.max(1);
        // A relative repaint starts at the currently tracked live top. This
        // may be bottom-aligned after an explicit rebuild; using the original
        // startup anchor here would forget that placement and cause the next
        // history insertion to clear stale rows at the wrong location.
        let current_top = self.area.y.min(height - 1);
        let overflow = (current_top as usize)
            .saturating_add(live_rows)
            .saturating_sub(height as usize);
        let y = current_top.saturating_sub(overflow as u16);
        let visible = live_rows.min(height as usize) as u16;
        self.area = Rect::new(0, y, size.width, visible);
        self.last_screen_size = size;
        let bottom = y.saturating_add(visible.saturating_sub(1));
        self.last_cursor = Position::new(
            caret_column.min(size.width.saturating_sub(1)),
            bottom.saturating_sub(caret_rows_up),
        );
    }

    fn layout_from_anchor(&mut self, size: Size, live_rows: usize, anchor: u16) -> usize {
        let height = size.height.max(1);
        let anchor = anchor.min(height - 1);
        let available = height.saturating_sub(anchor) as usize;
        let visible = live_rows.min(available);
        let clipped = live_rows.saturating_sub(visible);
        let y = height.saturating_sub(visible as u16).max(anchor);
        self.area = Rect::new(0, y, size.width, visible as u16);
        self.last_screen_size = size;
        clipped
    }
}

/// Display width of a character in cells (0 for combining, 2 for wide).
pub fn char_width(c: char) -> u16 {
    (UnicodeWidthChar::width(c).unwrap_or(0) as u16).max(1)
}

/// Display width of a string in cells.
pub fn str_width(s: &str) -> u16 {
    UnicodeWidthStr::width(s) as u16
}

/// Width available to an inline main-buffer UI.
///
/// The final terminal column is deliberately reserved. Writing into it places
/// xterm-compatible terminals into wrap-pending state; a later width change
/// may then reflow volatile UI rows into native scrollback before the
/// application receives `SIGWINCH`.
pub const fn inline_content_width(terminal_width: u16) -> Option<u16> {
    match terminal_width.checked_sub(1) {
        Some(0) | None => None,
        width => width,
    }
}

#[cfg(test)]
mod tests {
    use super::{InlineViewport, Position, Rect, Size, inline_content_width, str_width};

    #[test]
    fn size_and_position_are_plain() {
        let size = Size::new(80, 24);
        assert_eq!((size.width, size.height), (80, 24));
        let pos = Position::new(3, 2);
        assert_eq!((pos.col, pos.row), (3, 2));
    }

    #[test]
    fn rect_clamps_into_cells() {
        let rect = Rect::new(0, 0, 10, 5);
        assert_eq!(rect.clamp(Position::new(9, 4)), Position::new(9, 4));
        // Out of range -> clamped to the last cell.
        assert_eq!(rect.clamp(Position::new(10, 9)), Position::new(9, 4));
        assert_eq!(rect.clamp(Position::new(999, 999)), Position::new(9, 4));
    }

    #[test]
    fn width_helpers_respect_wide_chars() {
        assert_eq!(str_width("界界a"), 5);
        assert_eq!(str_width("abc"), 3);
    }

    #[test]
    fn inline_ui_reserves_the_wrap_pending_column() {
        assert_eq!(inline_content_width(80), Some(79));
        assert_eq!(inline_content_width(2), Some(1));
        assert_eq!(inline_content_width(1), None);
        assert_eq!(inline_content_width(0), None);
    }

    #[test]
    fn inline_viewport_bottom_aligns_and_clips_from_the_top() {
        let mut viewport = InlineViewport::new(Size::new(20, 6), Position::new(0, 2));
        assert_eq!(viewport.layout(Size::new(20, 6), 3), 0);
        assert_eq!(viewport.area(), Rect::new(0, 3, 20, 3));

        assert_eq!(viewport.layout(Size::new(20, 4), 6), 4);
        assert_eq!(viewport.area(), Rect::new(0, 2, 20, 2));

        assert_eq!(viewport.layout_after_purge(Size::new(20, 4), 6), 2);
        assert_eq!(viewport.area(), Rect::new(0, 0, 20, 4));
    }

    #[test]
    fn relative_draw_preserves_a_rebuilt_bottom_aligned_top() {
        let mut viewport = InlineViewport::new(Size::new(20, 8), Position::new(0, 0));
        viewport.layout_after_purge(Size::new(20, 8), 3);
        assert_eq!(viewport.area(), Rect::new(0, 5, 20, 3));

        viewport.record_relative_layout(Size::new(20, 8), 3, 0, 4);

        assert_eq!(viewport.area(), Rect::new(0, 5, 20, 3));
        assert_eq!(viewport.last_cursor(), Position::new(4, 7));
    }
}
