//! Region composition and live-layout normalization.

use crate::ui::command::CommandRegistry;
use crate::ui::components::agent_picker::AgentPickerView;
use crate::ui::components::approval::ApprovalView;
use crate::ui::components::exit_confirmation::ExitConfirmationView;
use crate::ui::components::input::InputView;
use crate::ui::components::model_picker::ModelPickerView;
use crate::ui::components::palette::PaletteView;
use crate::ui::components::permissions_picker::PermissionsPickerView;
use crate::ui::components::plan_handoff::PlanHandoffView;
use crate::ui::components::provider_setup::ProviderSetupView;
use crate::ui::components::session_picker::SessionPickerView;
use crate::ui::components::state_band::StateBandView;
use crate::ui::components::status::StatusView;
use crate::ui::components::transcript::TranscriptView;
use crate::ui::components::{RegionView, ViewContext, ViewEnv};
use crate::ui::modal::Modal;
use crate::ui::overlay::OverlayState;
use crate::ui::screen::{LiveContent, Screen};
use pluto_tui::theme::Theme;
use pluto_tui::view::FrameBuilder;

#[cfg(test)]
use crate::ui::command::test_registry;

use pluto_tui::frame::Frame;
use pluto_tui::render::Region;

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
    let mut ctx = ViewContext::new(ViewEnv { screen, registry }, width, theme);

    let hints = if include_history {
        TranscriptView.render(&mut ctx)
    } else {
        TranscriptView::render_live_only(&mut ctx)
    };

    if screen.experiments().state_band() {
        compose_state_band_tail(&mut ctx, screen, width, term_height, theme, registry, hints);
    } else {
        // One precedence, shared with `UiState::reduce_key`: the front modal owns
        // the live tail and suppresses the composer below it. Deciding here with a
        // second if-chain is what let the renderer and the key router disagree.
        match screen.active_modal() {
            Some(Modal::Approval(_)) => ApprovalView.render(&mut ctx),
            Some(Modal::Overlay(overlay)) => render_overlay(overlay, &mut ctx),
            None => PaletteView.render(&mut ctx),
        }
        let compact_session_update = matches!(
            screen.cemented().last().map(|item| &item.content),
            Some(LiveContent::SessionUpdate(_))
        );
        let palette_visible = screen.palette().is_some_and(|palette| !palette.dismissed);
        let approval_visible = screen.approval().is_some();
        let overlay_visible = screen.overlay().is_some();
        if !approval_visible {
            if needs_input_spacer(
                screen.layout.shows_input_chrome(),
                hints.cement_live_separator,
                compact_session_update,
                palette_visible || overlay_visible,
            ) {
                ctx.push_plain(Region::InputChrome, "", None);
            }
            render_input_tail(&mut ctx);
        } else {
            ExitConfirmationView.render(&mut ctx);
        }
    }

    let overlay_visible = screen.overlay().is_some();

    let has_live = ctx.lines.iter().any(|line| line.region == Region::Live);
    let transcript_live_height = ctx
        .lines
        .iter()
        .filter(|line| line.region != Region::Cement && line.region != Region::StateBand)
        .count();
    // An inline overlay must remain volatile even when the combined live
    // frame is taller than the viewport; otherwise its rows could be
    // accidentally promoted into transcript history.
    // The state band is volatile chrome. It is budgeted against the composer
    // above, and it may not turn that chrome pressure into a paragraph split
    // in the model's in-progress answer.
    let cement_live =
        !overlay_visible && has_live && transcript_live_height > term_height.max(1) as usize;

    FrameBuilder::new().cement_live(cement_live).finish(ctx)
}

/// Compose the experiment's state band without changing the shipped branch
/// above. Its stable boundary is the same `Screen` state the old live tail
/// used; the variation is only which region renders model/provider status.
fn compose_state_band_tail(
    ctx: &mut ViewContext,
    screen: &Screen,
    width: u16,
    term_height: u16,
    theme: &Theme,
    registry: &CommandRegistry,
    hints: crate::ui::components::TranscriptHints,
) {
    // Keep modal precedence singular. Approval remains the existing dedicated
    // action surface; an ordinary overlay remains the front surface and
    // temporarily covers the band just as it covers other live chrome.
    let (front_is_overlay, approval_is_front) = match screen.active_modal() {
        Some(Modal::Approval(_)) => {
            ApprovalView.render(ctx);
            (true, true)
        }
        Some(Modal::Overlay(overlay)) => {
            render_overlay(overlay, ctx);
            (true, false)
        }
        None => {
            PaletteView.render(ctx);
            (false, false)
        }
    };

    let compact_session_update = matches!(
        screen.cemented().last().map(|item| &item.content),
        Some(LiveContent::SessionUpdate(_))
    );
    // A slash palette can remain behind a newly-arrived approval. It is not a
    // front surface in that state, so it must not suppress the band selected
    // by the same active-modal decision above.
    let palette_visible =
        !approval_is_front && screen.palette().is_some_and(|palette| !palette.dismissed);
    let overlay_visible = screen.overlay().is_some();
    let input_spacer = needs_input_spacer(
        screen.layout.shows_input_chrome(),
        hints.cement_live_separator,
        compact_session_update,
        palette_visible || overlay_visible,
    );

    // Render the composer/status tail first into a scratch context. This is
    // the actual production view path, not a hand-maintained row estimate, so
    // wrapping input or statusline segments cannot let state chrome push the
    // composer below the viewport.
    let mut tail_without_spacer = ViewContext::new(ViewEnv { screen, registry }, width, theme);
    if approval_is_front {
        ExitConfirmationView.render(&mut tail_without_spacer);
    } else {
        render_input_tail(&mut tail_without_spacer);
    }
    let occupied_live = ctx
        .lines
        .iter()
        .filter(|line| line.region != Region::Cement)
        .count()
        .saturating_add(tail_without_spacer.lines.len());
    let band_gap_rows = usize::from(hints.live_activity);
    // The band is useful status chrome, but it may not displace either the
    // composer or the model's live content. With no remaining row budget it
    // yields for this frame; the next repaint can restore it as soon as the
    // transcript contracts.
    let band_budget =
        (term_height.max(1) as usize).saturating_sub(occupied_live.saturating_add(band_gap_rows));
    let mut band = ViewContext::new(ViewEnv { screen, registry }, width, theme);
    let band_rendered = band_budget > 0
        && !front_is_overlay
        && !palette_visible
        && StateBandView::render_limited(&mut band, band_budget);

    if band_rendered {
        if band_gap_rows > 0 {
            ctx.push_plain(Region::StateBand, "", None);
        }
        ctx.lines.extend(band.lines);
        trim_activity_live_to_fit(
            ctx,
            term_height,
            tail_without_spacer.lines.len(),
            hints.live_activity,
        );
        append_tail(ctx, tail_without_spacer);
        return;
    }

    // No model/provider state exists, or a dedicated surface is in front, so
    // preserve the normal live-tail boundary. The band never consumes this
    // spacer; that makes its height accounting a monotonic subtraction.
    let mut tail = ViewContext::new(ViewEnv { screen, registry }, width, theme);
    if approval_is_front {
        ExitConfirmationView.render(&mut tail);
    } else {
        if input_spacer {
            tail.push_plain(Region::InputChrome, "", None);
        }
        render_input_tail(&mut tail);
    }
    trim_activity_live_to_fit(ctx, term_height, tail.lines.len(), hints.live_activity);
    append_tail(ctx, tail);
}

/// Keep the composer visible when the activity rail is taller than the live
/// viewport. The rail is volatile detail, so its middle rows may be clipped;
/// the heading and closing gutter survive whenever there is room for two rows.
/// Model Markdown is deliberately excluded: its overflow still follows the
/// existing paragraph-safe cement transition instead of being discarded by
/// layout chrome.
fn trim_activity_live_to_fit(
    ctx: &mut ViewContext,
    term_height: u16,
    tail_rows: usize,
    activity_live: bool,
) {
    if !activity_live {
        return;
    }
    let live_rows = ctx
        .lines
        .iter()
        .filter(|line| line.region == Region::Live)
        .count();
    let non_live_rows = ctx
        .lines
        .iter()
        .filter(|line| line.region != Region::Cement && line.region != Region::Live)
        .count();
    let max_live_rows =
        (term_height.max(1) as usize).saturating_sub(non_live_rows.saturating_add(tail_rows));
    if live_rows <= max_live_rows {
        return;
    }

    let keep_last = usize::from(max_live_rows >= 2);
    let keep_first = max_live_rows.saturating_sub(keep_last);
    let last_live = live_rows.saturating_sub(1);
    let mut seen_live = 0usize;
    ctx.lines.retain(|line| {
        if line.region != Region::Live {
            return true;
        }
        let keep = seen_live < keep_first || (keep_last == 1 && seen_live == last_live);
        seen_live += 1;
        keep
    });
}

fn render_overlay(overlay: &OverlayState, ctx: &mut ViewContext) {
    match overlay {
        OverlayState::ModelPicker(_) => ModelPickerView.render(ctx),
        OverlayState::AgentPicker(_) => AgentPickerView.render(ctx),
        OverlayState::ProviderSetup(_) => ProviderSetupView.render(ctx),
        OverlayState::SessionPicker(_) => SessionPickerView.render(ctx),
        OverlayState::PermissionsPicker(_) => PermissionsPickerView.render(ctx),
        OverlayState::PlanHandoff(_) => PlanHandoffView.render(ctx),
    }
}

/// The portion below the state band. It is rendered into the final context on
/// the legacy path and into a scratch context on the experiment path so the
/// latter can reserve its exact height before choosing band detail.
fn render_input_tail(ctx: &mut ViewContext) {
    InputView.render(ctx);
    // Zen hides ordinary status metrics, but an automatic host-approval
    // indicator is a security boundary and must remain visible.
    if ctx.env.screen.layout.shows_status() || ctx.env.screen.auto_approve {
        StatusView.render(ctx);
    }
    ExitConfirmationView.render(ctx);
}

fn append_tail(ctx: &mut ViewContext, tail: ViewContext) {
    ctx.caret_column = tail.caret_column;
    ctx.lines.extend(tail.lines);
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
