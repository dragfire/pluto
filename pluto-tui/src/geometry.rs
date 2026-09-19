//! Geometry primitives. Layout functions
//! produce `Rect`s from `Size` constraints; the input caret and wrapped rows
//! are derived once from a single authoritative layout result.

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

/// Main-buffer area occupied by volatile UI rows.
///
/// The live block (composer + status) follows the transcript content down the
/// screen as cement rows accumulate, and only pins to the bottom once the
/// transcript genuinely fills the terminal. `shell_floor` initially honors the
/// shell cursor so startup never paints over shell output above Pluto; a
/// settled resize rebuild purges the terminal and resets the floor to the top
/// of the rebuilt screen. `cement_rows` is the cumulative number of cement
/// (scrollback) rows currently interleaved above the live block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InlineViewport {
    area: Rect,
    last_screen_size: Size,
    last_cursor: Position,
    /// Hard floor so startup never paints over shell output above Pluto.
    shell_floor: u16,
    /// Cumulative rows of cement/scrollback content above the live block.
    cement_rows: usize,
}

impl InlineViewport {
    pub fn new(size: Size, cursor: Position) -> Self {
        let height = size.height.max(1);
        let floor = cursor.row.min(height - 1);
        Self {
            area: Rect::new(0, floor, size.width, height.saturating_sub(floor)),
            last_screen_size: size,
            last_cursor: Position::new(cursor.col.min(size.width.saturating_sub(1)), floor),
            shell_floor: floor,
            cement_rows: 0,
        }
    }

    pub fn area(&self) -> Rect {
        self.area
    }

    pub fn last_cursor(&self) -> Position {
        self.last_cursor
    }

    /// Advance the content cursor by `appended_rows` (newly cemented rows
    /// pushed into the scroll region this frame) and place the live block with
    /// its the top following that cursor. The block follows the transcript down
    /// and clamps at the bottom once the transcript fills the screen. Returns
    /// how many oldest live rows must be clipped.
    pub fn layout(&mut self, size: Size, live_rows: usize, appended_rows: usize) -> usize {
        self.cement_rows = self.cement_rows.saturating_add(appended_rows);
        self.layout_from_anchor(size, live_rows)
    }

    /// Rebuild layout after a purge, where row zero is the new anchor and the
    /// replayed `replayed_rows` of cement sit above the live block. Returns how
    /// many oldest live rows must be clipped.
    pub fn layout_after_purge(
        &mut self,
        size: Size,
        live_rows: usize,
        replayed_rows: usize,
    ) -> usize {
        self.shell_floor = 0;
        self.cement_rows = replayed_rows;
        self.layout_from_anchor(size, live_rows)
    }

    /// Recompute placement after a full-height volatile surface displaced the
    /// visible transcript, without treating canonical cement as a new append.
    /// The surface occupied the entire main buffer, so the startup shell floor
    /// is no longer a visible placement anchor; resetting it lets the restored
    /// transcript begin at row zero while native scrollback stays untouched.
    ///
    /// `covered_top` is the row the live block sat on before the surface
    /// covered it, and the restored block returns to it rather than to an
    /// anchor recomputed from the canonical history. The two differ whenever
    /// the live block shrank while the surface was up — the state band goes
    /// away as the composer takes focus, which is exactly what opening a
    /// palette does — and the recomputed anchor is lower, so the cement band
    /// above it grows. It can only grow by redrawing rows that scrolled into
    /// native scrollback before the surface opened, which is where they still
    /// are: the transcript then shows them twice.
    pub(crate) fn layout_with_cement_rows(
        &mut self,
        size: Size,
        live_rows: usize,
        cement_rows: usize,
        covered_top: Option<u16>,
    ) -> usize {
        self.shell_floor = 0;
        self.cement_rows = cement_rows;
        let clipped = self.layout_from_anchor(size, live_rows);
        let Some(covered_top) = covered_top else {
            return clipped;
        };
        if covered_top >= self.area.y {
            return clipped;
        }
        self.reclaim_vacated_live_rows(size, live_rows, covered_top)
    }

    pub(crate) fn shell_floor(&self) -> u16 {
        self.shell_floor
    }

    /// Reclaim rows vacated when a live region (notably a command palette)
    /// closes at the same time new cement is appended. The normal cumulative
    /// anchor reserves the whole old live height; after the new cement fills
    /// only part of it, placing the remaining live rows at that anchor leaves
    /// a blank band in the terminal. This changes placement only — the
    /// canonical cement cursor remains monotonic for later appends.
    pub fn reclaim_vacated_live_rows(&mut self, size: Size, live_rows: usize, top: u16) -> usize {
        let height = size.height.max(1);
        let top = top.min(height.saturating_sub(1));
        let visible = capped_u16(live_rows).min(height.saturating_sub(top));
        self.area = Rect::new(0, top, size.width, visible);
        self.last_screen_size = size;
        live_rows.saturating_sub(visible as usize)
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
        let y = current_top.saturating_sub(capped_u16(overflow));
        let visible = capped_u16(live_rows.min(height as usize));
        self.area = Rect::new(0, y, size.width, visible);
        self.last_screen_size = size;
        let bottom = y.saturating_add(visible.saturating_sub(1));
        self.last_cursor = Position::new(
            caret_column.min(size.width.saturating_sub(1)),
            bottom.saturating_sub(caret_rows_up),
        );
    }

    fn layout_from_anchor(&mut self, size: Size, live_rows: usize) -> usize {
        let height = size.height.max(1);
        let floor = self.shell_floor.min(height - 1);
        // The live block pins at the bottom once the transcript occupies the
        // whole screen (max top). Until then it tracks the cement cursor.
        let max_top = height.saturating_sub(capped_u16(live_rows).min(height));
        let top = capped_u16(self.cement_rows).clamp(floor.min(max_top), max_top);
        let visible = capped_u16(live_rows).min(height.saturating_sub(top));
        let clipped = live_rows.saturating_sub(visible as usize);
        self.area = Rect::new(0, top, size.width, visible);
        self.last_screen_size = size;
        clipped
    }
}

/// Cap a row or cell count at the terminal protocol's coordinate limit.
/// Saturation must precede layout arithmetic; truncation can wrap a large
/// transcript back to the top of the screen.
pub fn capped_u16(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

/// Display width of a character in cells (0 for combining, 2 for wide).
pub fn char_width(c: char) -> u16 {
    capped_u16(UnicodeWidthChar::width(c).unwrap_or(1))
}

/// Display width of a string in cells.
pub fn str_width(s: &str) -> u16 {
    capped_u16(UnicodeWidthStr::width(s))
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
    #[test]
    fn large_transcripts_do_not_wrap_terminal_coordinates() {
        let size = super::Size::new(80, 24);
        let mut viewport = super::InlineViewport::new(size, super::Position::new(0, 0));
        assert_eq!(viewport.layout(size, 3, 65_536), 0);
        assert_eq!(viewport.area().y, 21);
        assert_eq!(viewport.layout(size, 65_536, 0), 65_536 - 24);
        assert_eq!(viewport.area(), super::Rect::new(0, 0, 80, 24));
        assert_eq!(super::str_width(&"x".repeat(65_536)), u16::MAX);
        assert_eq!(super::str_width(&"x".repeat(65_535)), u16::MAX);
    }

    use super::{
        InlineViewport, Position, Rect, Size, char_width, inline_content_width, str_width,
    };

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
    fn char_width_preserves_combining_and_wide_character_widths() {
        assert_eq!(char_width('e'), 1);
        assert_eq!(char_width('\u{301}'), 0);
        assert_eq!(char_width('界'), 2);
    }

    #[test]
    fn inline_ui_reserves_the_wrap_pending_column() {
        assert_eq!(inline_content_width(80), Some(79));
        assert_eq!(inline_content_width(2), Some(1));
        assert_eq!(inline_content_width(1), None);
        assert_eq!(inline_content_width(0), None);
    }

    #[test]
    fn inline_viewport_follows_content_then_pins_at_bottom() {
        // Fresh pane, shell floor at the top: typing keeps the live block at
        // the top and each cement append advances it, never jumping to the
        // bottom of a mostly-empty screen.
        let mut viewport = InlineViewport::new(Size::new(20, 10), Position::new(0, 0));
        assert_eq!(viewport.layout(Size::new(20, 10), 6, 0), 0);
        assert_eq!(viewport.area(), Rect::new(0, 0, 20, 6));

        // Submit appends cement rows: the block rides down under the content.
        assert_eq!(viewport.layout(Size::new(20, 10), 6, 2), 0);
        assert_eq!(viewport.area(), Rect::new(0, 2, 20, 6));

        assert_eq!(viewport.layout(Size::new(20, 10), 6, 2), 0);
        assert_eq!(viewport.area(), Rect::new(0, 4, 20, 6));

        // Once the transcript fills the screen, the block pins at the bottom.
        assert_eq!(viewport.layout(Size::new(20, 10), 6, 5), 0);
        assert_eq!(viewport.area(), Rect::new(0, 4, 20, 6));
    }

    #[test]
    fn inline_viewport_clips_oldest_live_rows_from_the_top() {
        let mut viewport = InlineViewport::new(Size::new(20, 4), Position::new(0, 0));
        assert_eq!(viewport.layout(Size::new(20, 4), 8, 2), 4);
        assert_eq!(viewport.area(), Rect::new(0, 0, 20, 4));
    }

    #[test]
    fn inline_viewport_never_paints_above_the_shell_floor() {
        // Shell cursor at row 2: even with no cement yet, the live block must
        // not climb above the shell floor (row 2) on startup.
        let mut viewport = InlineViewport::new(Size::new(20, 6), Position::new(0, 2));
        assert_eq!(viewport.layout(Size::new(20, 6), 3, 0), 0);
        assert_eq!(viewport.area(), Rect::new(0, 2, 20, 3));
    }

    #[test]
    fn relative_draw_preserves_a_rebuilt_content_following_top() {
        let mut viewport = InlineViewport::new(Size::new(20, 8), Position::new(0, 0));
        viewport.layout_after_purge(Size::new(20, 8), 3, 3);
        assert_eq!(viewport.area(), Rect::new(0, 3, 20, 3));

        viewport.record_relative_layout(Size::new(20, 8), 3, 0, 4);

        assert_eq!(viewport.area(), Rect::new(0, 3, 20, 3));
        assert_eq!(viewport.last_cursor(), Position::new(4, 5));
    }
}
