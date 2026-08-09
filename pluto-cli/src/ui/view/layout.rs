//! Region composition and live-layout normalization.

use crate::theme::Theme;
use crate::ui::command::CommandRegistry;
use crate::ui::components::input::InputView;
use crate::ui::components::palette::PaletteView;
use crate::ui::components::status::StatusView;
use crate::ui::components::transcript::TranscriptView;
use crate::ui::components::{View, ViewContext};
use crate::ui::model::Screen;

use super::{Caret, Frame, Region, RenderLine};

#[cfg(test)]
pub fn layout(screen: &Screen, width: u16, term_height: u16, theme: &Theme) -> Frame {
    let registry = crate::ui::command::test_registry();
    layout_with_registry(screen, width, term_height, theme, &registry)
}

pub fn layout_with_registry(
    screen: &Screen,
    width: u16,
    term_height: u16,
    theme: &Theme,
    registry: &CommandRegistry,
) -> Frame {
    layout_impl(screen, width, term_height, theme, registry, true)
}

pub fn layout_live_with_registry(
    screen: &Screen,
    width: u16,
    term_height: u16,
    theme: &Theme,
    registry: &CommandRegistry,
) -> Frame {
    layout_impl(screen, width, term_height, theme, registry, false)
}

fn layout_impl(
    screen: &Screen,
    width: u16,
    term_height: u16,
    theme: &Theme,
    registry: &CommandRegistry,
    include_history: bool,
) -> Frame {
    let width = width.max(1);
    let mut ctx = ViewContext::new(screen, registry, width, theme);

    if include_history {
        TranscriptView.render(&mut ctx);
    } else {
        TranscriptView::render_live_only(&mut ctx);
    }

    // The palette is part of the live tail, so its rows naturally contribute
    // to caret derivation and repaint height.
    PaletteView.render(&mut ctx);
    let compact_session_update = matches!(
        screen.cemented.last().map(|item| &item.content),
        Some(crate::ui::model::LiveContent::SessionUpdate(_))
    );
    let palette_visible = screen.palette().is_some_and(|palette| !palette.dismissed);
    // Transcript's input box supplies its own visual boundary. Zen has no
    // chrome, so its ordinary composer needs one spacer; an open palette is
    // already the composer's visual boundary and stays attached to it.
    let zen_input_spacer = !palette_visible && !screen.layout.shows_input_chrome();
    if (screen.layout.shows_input_chrome()
        && !ctx.cement_live_separator
        && !compact_session_update
        && !palette_visible)
        || zen_input_spacer
    {
        ctx.push_plain(Region::InputChrome, "", None);
    }
    InputView.render(&mut ctx);
    if screen.layout.shows_status() {
        StatusView.render(&mut ctx);
    }

    let input_caret_column = ctx.input_caret_column;
    let lines = ctx.lines;
    let live_height = lines
        .iter()
        .filter(|line| line.region != Region::Cement)
        .count();
    let caret = derive_caret(&lines, live_height, input_caret_column, width);
    let has_live = lines.iter().any(|line| line.region == Region::Live);
    let cement_live = has_live && live_height > term_height.max(1) as usize;

    Frame {
        lines,
        cement_live,
        live_height,
        caret,
    }
}

/// Normalize a full frame, applying the overflow cement transition at most
/// once before the final layout pass.
#[cfg(test)]
pub fn normalize(screen: &mut Screen, theme: &Theme, width: u16, term_height: u16) -> Frame {
    let registry = crate::ui::command::test_registry();
    normalize_with_registry(screen, theme, width, term_height, &registry)
}

pub fn normalize_with_registry(
    screen: &mut Screen,
    theme: &Theme,
    width: u16,
    term_height: u16,
    registry: &CommandRegistry,
) -> Frame {
    let mut next = layout_with_registry(screen, width, term_height, theme, registry);
    if next.cement_live {
        screen.cement_live_prefix();
        next = layout_with_registry(screen, width, term_height, theme, registry);
    }
    next
}

pub fn normalize_live_with_registry(
    screen: &mut Screen,
    theme: &Theme,
    width: u16,
    term_height: u16,
    registry: &CommandRegistry,
) -> Frame {
    let mut next = layout_live_with_registry(screen, width, term_height, theme, registry);
    if next.cement_live {
        screen.cement_live_prefix();
        next = layout_live_with_registry(screen, width, term_height, theme, registry);
    }
    next
}

/// Derive the cursor from the last composer row. The composer reports the
/// measured column because a whole-input width cannot locate a wrapped caret.
fn derive_caret(
    lines: &[RenderLine],
    live_height: usize,
    caret_column: usize,
    width: u16,
) -> Option<Caret> {
    let caret_idx = lines
        .iter()
        .rposition(|line| line.region == Region::InputContent)?;
    let live_before_including_caret = lines[..=caret_idx]
        .iter()
        .filter(|line| line.region != Region::Cement)
        .count();
    let rows_up = live_height.saturating_sub(live_before_including_caret) as u16;
    let columns = width.max(4) as usize;
    let col = caret_column.min(columns.saturating_sub(1)) as u16;
    Some(Caret { rows_up, col })
}
