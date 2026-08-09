//! Bounded replay of cemented transcript history.

use crate::theme::Theme;
use crate::ui::components::transcript::{render_cemented_block, render_item};
use crate::ui::frame::EmissionState;
use crate::ui::model::Screen;
use crate::ui::render::{Attributes, Span};

use super::{Region, RenderLine};

/// Render the newest canonical cement rows needed for resize replay.
///
/// Items are formatted newest-to-oldest, then restored to chronological
/// order. The cap trims only emitted rows; `Screen` remains untouched.
pub fn render_history_tail(
    screen: &Screen,
    width: u16,
    theme: &Theme,
    max_rows: Option<usize>,
) -> (Vec<RenderLine>, EmissionState, usize) {
    let truncated_total = screen
        .cemented
        .iter()
        .filter(|item| item.content.is_expandable_tool())
        .count();
    // A live or held tool row needs the same separator as a rendered live
    // block, even when no tool remains in `running`.
    let live_visible = !screen.running.is_empty()
        || screen.has_held_results()
        || !render_item(&screen.live, width, screen.tick, theme, screen.layout).is_empty();
    let mut truncated_ordinal = truncated_total;
    let mut blocks = Vec::new();
    let mut rows = 0usize;
    let mut formatted_items = 0usize;
    let mut newer_visible = live_visible;
    let mut newer_continues_rail = false;
    let mut latest_rows = 0usize;
    let latest_id = screen.cemented.last().map(|item| item.id);

    for item in screen.cemented.iter().rev() {
        let ordinal = item.content.is_expandable_tool().then(|| {
            let ordinal = truncated_ordinal;
            truncated_ordinal = truncated_ordinal.saturating_sub(1);
            ordinal
        });
        let spans = render_cemented_block(item, width, screen.tick, theme, screen.layout, ordinal);
        formatted_items += 1;
        let mut block = spans
            .into_iter()
            .map(|row| RenderLine {
                region: Region::Cement,
                spans: row,
                cement_id: Some(item.id),
                attributes: Attributes::default(),
            })
            .collect::<Vec<_>>();
        if !block.is_empty() && newer_visible && !newer_continues_rail {
            block.push(RenderLine {
                region: Region::Cement,
                spans: vec![Span::plain("")],
                cement_id: Some(item.id),
                attributes: Attributes::default(),
            });
        }
        if latest_id == Some(item.id) {
            latest_rows = block.len();
        }
        if block.is_empty() {
            continue;
        }
        newer_visible = true;
        newer_continues_rail = item.continues_rail();
        rows += block.len();
        blocks.push(block);
        if max_rows.is_some_and(|limit| rows >= limit) {
            break;
        }
    }

    blocks.reverse();
    let mut lines = blocks.into_iter().flatten().collect::<Vec<_>>();
    if let Some(limit) = max_rows
        && lines.len() > limit
    {
        lines.drain(..lines.len() - limit);
    }
    let emission = latest_id.map_or_else(Default::default, |id| EmissionState {
        emitted_cement: id,
        emitted_rows: latest_rows,
    });
    (lines, emission, formatted_items)
}
