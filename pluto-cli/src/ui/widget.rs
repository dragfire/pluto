//! Small compositional widget model (UI_FRAMEWORK_PLAN.md, Phase 7). Widgets
//! emit render nodes only — cursor placement, scrollback, and terminal I/O
//! remain backend/core responsibilities. A deliberately small grid of
//! primitives; larger trait hierarchies are deferred until a second screen
//! needs them.

#![allow(dead_code)] // framework foundation: consumed once the runtime wires phases 8-9
use crate::ui::geometry::{Rect, Size};
use crate::ui::render::{Attributes, Region, RenderLine, Span};

/// Layout constraints handed to `Widget::measure`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Constraints {
    pub max_width: u16,
    pub max_height: u16,
}

impl Constraints {
    pub fn new(max_width: u16, max_height: u16) -> Self {
        Self {
            max_width,
            max_height,
        }
    }
}

/// Accumulator a widget renders styled lines into during `Widget::render`.
#[derive(Debug, Default)]
pub struct RenderContext {
    pub lines: Vec<RenderLine>,
}

impl RenderContext {
    pub fn push(&mut self, region: Region, spans: Vec<Span>) {
        self.lines.push(RenderLine {
            region,
            spans,
            cement_id: None,
            attributes: Attributes::default(),
        });
    }
}

/// A stateless rendering unit: knows its size and can emit render nodes into
/// an area.
pub trait Widget {
    fn measure(&self, constraints: Constraints) -> Size;
    fn render(&self, area: Rect, out: &mut RenderContext);
}

/// A single styled run of text.
pub struct Text {
    pub spans: Vec<Span>,
    pub region: Region,
}

impl Text {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            spans: vec![Span::plain(text)],
            region: Region::Live,
        }
    }
}

impl Widget for Text {
    fn measure(&self, constraints: Constraints) -> Size {
        let width = self
            .spans
            .iter()
            .map(|s| s.display_width())
            .max()
            .unwrap_or(0);
        Size::new(width.min(constraints.max_width), 1)
    }

    fn render(&self, area: Rect, out: &mut RenderContext) {
        let _ = area;
        out.push(self.region, self.spans.clone());
    }
}

/// Vertical stack of children, each measured to its natural height.
pub struct Column {
    pub children: Vec<Box<dyn Widget>>,
}

impl Widget for Column {
    fn measure(&self, constraints: Constraints) -> Size {
        let mut width = 0u16;
        let mut height = 0u16;
        for child in &self.children {
            let size = child.measure(Constraints::new(constraints.max_width, u16::MAX));
            width = width.max(size.width);
            height = height
                .saturating_add(size.height)
                .min(constraints.max_height);
        }
        Size::new(width.min(constraints.max_width), height)
    }

    fn render(&self, area: Rect, out: &mut RenderContext) {
        let mut y = area.y;
        for child in &self.children {
            let size = child.measure(Constraints::new(area.width, area.height));
            let child_area = Rect::new(area.x, y, area.width, size.height);
            child.render(child_area, out);
            y = y.saturating_add(size.height);
        }
    }
}

/// Reserved vertical whitespace.
pub struct Spacer {
    pub height: u16,
}

impl Widget for Spacer {
    fn measure(&self, _constraints: Constraints) -> Size {
        Size::new(0, self.height)
    }

    fn render(&self, _area: Rect, _out: &mut RenderContext) {}
}

#[cfg(test)]
mod tests {
    use super::{Column, Constraints, RenderContext, Spacer, Text, Widget};
    use crate::ui::geometry::Rect;
    use crate::ui::render::Region;

    #[test]
    fn column_measures_to_children() {
        let col = Column {
            children: vec![Box::new(Text::plain("aa")), Box::new(Spacer { height: 2 })],
        };
        let size = col.measure(Constraints::new(80, 24));
        assert_eq!((size.width, size.height), (2, 3));
    }

    #[test]
    fn column_renders_lines_in_order() {
        let col = Column {
            children: vec![Box::new(Text::plain("one")), Box::new(Text::plain("two"))],
        };
        let mut ctx = RenderContext { lines: Vec::new() };
        col.render(Rect::new(0, 0, 10, 5), &mut ctx);
        assert_eq!(ctx.lines.len(), 2);
        assert_eq!(ctx.lines[0].spans[0].text(), "one");
        assert_eq!(ctx.lines[1].spans[0].text(), "two");
        assert_eq!(ctx.lines[0].region, Region::Live);
    }
}
