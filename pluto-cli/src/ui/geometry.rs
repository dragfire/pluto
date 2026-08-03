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

/// Display width of a character in cells (0 for combining, 2 for wide).
pub fn char_width(c: char) -> u16 {
    (UnicodeWidthChar::width(c).unwrap_or(0) as u16).max(1)
}

/// Display width of a string in cells.
pub fn str_width(s: &str) -> u16 {
    UnicodeWidthStr::width(s) as u16
}

#[cfg(test)]
mod tests {
    use super::{Position, Rect, Size, str_width};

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
}
