//! Bounded replay of cemented transcript history.

use crate::ui::components::transcript::{
    LiveRenderLiveness, render_cemented_block, render_item_with_policy,
};
use crate::ui::screen::Screen;
use crate::ui::transcript::LiveContent;
use pluto_tui::frame::EmissionState;
use pluto_tui::render::{Attributes, Span};
use pluto_tui::theme::Theme;

use pluto_tui::render::{Region, RenderLine, ReplayScope};

/// Render the newest canonical cement rows needed for resize replay.
///
/// Items are formatted newest-to-oldest, then restored to chronological
/// order. The cap trims only emitted rows; `Screen` remains untouched.
pub fn render_history_tail(
    screen: &Screen,
    width: u16,
    theme: &Theme,
    max_rows: Option<usize>,
) -> (Vec<RenderLine>, EmissionState, usize, ReplayScope) {
    let truncated_total = screen
        .transcript()
        .cemented()
        .iter()
        .filter(|item| item.is_expandable_tool())
        .count();
    // A live or held tool row needs the same separator as a rendered live
    // block, even when no tool remains in `running`.
    let live_visible = !screen.transcript().running().is_empty()
        || screen.transcript().has_held_results()
        || !render_item_with_policy(
            screen.transcript().live(),
            width,
            screen.turn().tick(),
            LiveRenderLiveness::new(
                screen
                    .transcript()
                    .live_elapsed(screen.turn().elapsed(), screen.turn().reasoning_elapsed()),
                screen.turn().model_update_age(),
            ),
            theme,
            screen.statusline_state().layout(),
            screen.transcript().children(),
        )
        .is_empty();
    let mut truncated_ordinal = truncated_total;
    let mut blocks = Vec::new();
    let mut rows = 0usize;
    let mut formatted_items = 0usize;
    let mut newer_visible = live_visible;
    let mut newer_continues_rail = false;
    let mut latest_rows = 0usize;
    let mut omitted = false;
    let latest_id = screen
        .transcript()
        .cemented()
        .iter()
        .next_back()
        .map(|item| item.id);
    let initial_header = screen
        .transcript()
        .cemented()
        .iter()
        .find(|item| matches!(item.content, LiveContent::SessionHeader { .. }));

    let mut walked = screen.transcript().cemented().iter().rev().peekable();
    while let Some(item) = walked.next() {
        // The root header is orientation, not ordinary transcript tail. Replay
        // it once before the newest bounded suffix regardless of its age.
        if initial_header.is_some_and(|header| header.id == item.id) {
            continue;
        }
        let ordinal = item.is_expandable_tool().then(|| {
            let ordinal = truncated_ordinal;
            truncated_ordinal = truncated_ordinal.saturating_sub(1);
            ordinal
        });
        let spans = render_cemented_block(
            item,
            width,
            screen.turn().tick(),
            theme,
            screen.statusline_state().layout(),
            ordinal,
        );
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
            // Whether anything was left out is knowable only here, where the
            // bound is applied. A caller counting rendered items cannot tell a
            // complete header-only replay (no items walked) from a truncated
            // one, nor a block this rendered short from one it rendered whole.
            //
            // The root header is not an omission: the walk skips it because it
            // is replayed separately below, so finding it still pending means
            // the bound landed exactly on the end of the tail.
            omitted =
                walked.any(|pending| initial_header.is_none_or(|header| header.id != pending.id));
            break;
        }
    }

    blocks.reverse();
    let mut lines = initial_header.map_or_else(Vec::new, |item| {
        render_cemented_block(
            item,
            width,
            screen.turn().tick(),
            theme,
            screen.statusline_state().layout(),
            None,
        )
        .into_iter()
        .map(|spans| RenderLine {
            region: Region::Cement,
            spans,
            cement_id: Some(item.id),
            attributes: Attributes::default(),
        })
        .collect()
    });
    // The root header is rendered outside the reverse tail walk so a bounded
    // replay always retains session orientation. When it is the only cemented
    // block (a fresh session or `/clear`), it is also the latest block and its
    // rows must advance the emission watermark. Leaving `latest_rows` at zero
    // makes the next ordinary update append the header a second time.
    if initial_header.is_some_and(|header| latest_id == Some(header.id)) {
        latest_rows = lines.len();
    }
    let has_tail = !blocks.is_empty();
    let header_rows = lines.len() + usize::from(!lines.is_empty() && has_tail);
    if !lines.is_empty() && has_tail {
        let header_id = initial_header.map(|item| item.id);
        lines.push(RenderLine {
            region: Region::Cement,
            spans: vec![Span::plain("")],
            cement_id: header_id,
            attributes: Attributes::default(),
        });
    }
    lines.extend(blocks.into_iter().flatten());
    if let Some(limit) = max_rows
        && lines.len() > limit
    {
        // The cap applies to the replayable transcript suffix, never to the
        // initial header or the separator that makes it a distinct block.
        let tail_rows = lines.len().saturating_sub(header_rows);
        if tail_rows > limit {
            lines.drain(header_rows..header_rows + tail_rows - limit);
            omitted = true;
        }
    }
    // Complete only when nothing was left out. A cap that never bound still
    // yields the whole transcript, and a replay of the whole transcript makes
    // native scrollback a prefix of it again.
    let scope = if omitted {
        ReplayScope::Bounded
    } else {
        ReplayScope::Complete
    };
    let emission = latest_id.map_or_else(Default::default, |id| EmissionState {
        emitted_cement: id,
        emitted_rows: latest_rows,
    });
    (lines, emission, formatted_items, scope)
}
