//! Region composition and live-layout normalization.

use crate::ui::command::CommandRegistry;
use crate::ui::components::agent_picker::AgentPickerView;
use crate::ui::components::approval::ApprovalView;
use crate::ui::components::input::InputView;
use crate::ui::components::model_picker::ModelPickerView;
use crate::ui::components::palette::PaletteView;
use crate::ui::components::status::StatusView;
use crate::ui::components::transcript::TranscriptView;
use crate::ui::components::{View, ViewContext};
use crate::ui::model::{LiveContent, Screen};
use crate::ui::overlay::OverlayState;
use pluto_tui::theme::Theme;

#[cfg(test)]
use crate::ui::command::test_registry;

use super::{Caret, Frame, FramePresentation, Region, RenderLine};

#[cfg(test)]
pub fn layout(screen: &Screen, width: u16, term_height: u16, theme: &Theme) -> Frame {
    let registry = test_registry();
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

    if screen.presentation() == FramePresentation::Fullscreen {
        if let Some(overlay) = screen.overlay() {
            match overlay {
                OverlayState::ModelPicker(_) => ModelPickerView.render(&mut ctx),
                OverlayState::AgentPicker(_) => AgentPickerView.render(&mut ctx),
            }
        }
        let live_height = ctx.lines.len();
        return Frame {
            lines: ctx.lines,
            cement_live: false,
            live_height,
            // A fullscreen overlay may not have an editable input caret, but
            // the renderer still needs a bottom-row anchor to rewind to the
            // overlay's top on a subsequent redraw.
            caret: Some(Caret { rows_up: 0, col: 0 }),
            presentation: screen.presentation(),
        };
    }

    if include_history {
        TranscriptView.render(&mut ctx);
    } else {
        TranscriptView::render_live_only(&mut ctx);
    }

    // Approval is a focused palette: it owns the live tail while pending and
    // deliberately suppresses the composer below it.
    if screen.approval().is_some() {
        ApprovalView.render(&mut ctx);
    } else if let Some(overlay) = screen.overlay() {
        match overlay {
            OverlayState::ModelPicker(_) => ModelPickerView.render(&mut ctx),
            OverlayState::AgentPicker(_) => AgentPickerView.render(&mut ctx),
        }
    } else {
        PaletteView.render(&mut ctx);
    }
    let compact_session_update = matches!(
        screen.cemented.last().map(|item| &item.content),
        Some(LiveContent::SessionUpdate(_))
    );
    let palette_visible = screen.palette().is_some_and(|palette| !palette.dismissed);
    let approval_visible = screen.approval().is_some();
    let overlay_visible = screen.overlay().is_some();
    if !approval_visible {
        if needs_input_spacer(
            screen.layout.shows_input_chrome(),
            ctx.cement_live_separator,
            compact_session_update,
            palette_visible || overlay_visible,
        ) {
            ctx.push_plain(Region::InputChrome, "", None);
        }
        InputView.render(&mut ctx);
        if screen.layout.shows_status() {
            StatusView.render(&mut ctx);
        }
    }

    let input_caret_column = ctx.input_caret_column;
    let lines = ctx.lines;
    let live_height = lines
        .iter()
        .filter(|line| line.region != Region::Cement)
        .count();
    let caret = derive_caret(&lines, live_height, input_caret_column, width);
    let has_live = lines.iter().any(|line| line.region == Region::Live);
    // An inline overlay must remain volatile even when the combined live
    // frame is taller than the viewport; otherwise its rows could be
    // accidentally promoted into transcript history.
    let cement_live = !overlay_visible && has_live && live_height > term_height.max(1) as usize;

    Frame {
        lines,
        cement_live,
        live_height,
        caret,
        presentation: FramePresentation::Inline,
    }
}

/// Whether composition needs a blank boundary before the composer.
///
/// This stays in the compositor because the answer depends on output from the
/// transcript, palette, and input regions. An open palette is already the
/// boundary; transcript chrome and compact session updates provide their own.
fn needs_input_spacer(
    shows_input_chrome: bool,
    cement_live_separator: bool,
    compact_session_update: bool,
    palette_visible: bool,
) -> bool {
    if palette_visible {
        return false;
    }
    if !shows_input_chrome {
        return true;
    }
    !cement_live_separator && !compact_session_update
}

/// Normalize a full frame, applying the overflow cement transition at most
/// once before the final layout pass.
#[cfg(test)]
pub fn normalize(screen: &mut Screen, theme: &Theme, width: u16, term_height: u16) -> Frame {
    let registry = test_registry();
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

#[cfg(test)]
mod tests {
    use super::needs_input_spacer;

    #[test]
    fn input_spacer_policy_accounts_for_every_region_boundary() {
        for (name, chrome, cement_separator, compact_update, palette, expected) in [
            ("ordinary transcript", true, false, false, false, true),
            ("cement boundary", true, true, false, false, false),
            ("compact update", true, false, true, false, false),
            ("transcript palette", true, false, false, true, false),
            ("ordinary zen", false, false, false, false, true),
            ("zen palette", false, false, false, true, false),
        ] {
            assert_eq!(
                needs_input_spacer(chrome, cement_separator, compact_update, palette),
                expected,
                "{name}"
            );
        }
    }
}
