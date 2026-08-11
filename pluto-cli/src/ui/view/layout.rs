//! Region composition and live-layout normalization.

use crate::ui::command::CommandRegistry;
use crate::ui::components::agent_picker::AgentPickerView;
use crate::ui::components::approval::ApprovalView;
use crate::ui::components::exit_confirmation::ExitConfirmationView;
use crate::ui::components::input::InputView;
use crate::ui::components::model_picker::ModelPickerView;
use crate::ui::components::palette::PaletteView;
use crate::ui::components::status::StatusView;
use crate::ui::components::transcript::TranscriptView;
use crate::ui::components::{View, ViewContext, ViewEnv};
use crate::ui::model::{LiveContent, Screen};
use crate::ui::overlay::OverlayState;
use pluto_tui::theme::Theme;
use pluto_tui::view::FrameBuilder;

#[cfg(test)]
use crate::ui::command::test_registry;

use super::{Caret, Frame, FramePresentation, Region};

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
    let env = ViewEnv { screen, registry };
    let mut ctx = ViewContext::new(&env, width, theme);

    if screen.presentation() == FramePresentation::Fullscreen {
        if let Some(overlay) = screen.overlay() {
            match overlay {
                OverlayState::ModelPicker(_) => ModelPickerView.render(&mut ctx),
                OverlayState::AgentPicker(_) => AgentPickerView.render(&mut ctx),
            }
        }
        ExitConfirmationView.render(&mut ctx);
        // A fullscreen overlay may not have an editable input caret, but the
        // renderer still needs a bottom-row anchor to rewind on redraw.
        return FrameBuilder::new(screen.presentation())
            .fallback_caret(Some(Caret { rows_up: 0, col: 0 }))
            .finish(ctx);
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
            ctx.extra.cement_live_separator,
            compact_session_update,
            palette_visible || overlay_visible,
        ) {
            ctx.push_plain(Region::InputChrome, "", None);
        }
        InputView.render(&mut ctx);
        // Zen hides ordinary status metrics, but an automatic host-approval
        // indicator is a security boundary and must remain visible.
        if screen.layout.shows_status() || screen.auto_approve {
            StatusView.render(&mut ctx);
        }
    }
    ExitConfirmationView.render(&mut ctx);

    let live_height = ctx
        .lines
        .iter()
        .filter(|line| line.region != Region::Cement)
        .count();
    let has_live = ctx.lines.iter().any(|line| line.region == Region::Live);
    // An inline overlay must remain volatile even when the combined live
    // frame is taller than the viewport; otherwise its rows could be
    // accidentally promoted into transcript history.
    let cement_live = !overlay_visible && has_live && live_height > term_height.max(1) as usize;

    FrameBuilder::new(FramePresentation::Inline)
        .cement_live(cement_live)
        .finish(ctx)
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
