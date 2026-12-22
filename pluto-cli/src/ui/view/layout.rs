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
use crate::ui::components::transcript::{TranscriptHistoryState, TranscriptView};
use crate::ui::components::{RegionView, ViewContext, ViewEnv};
use crate::ui::modal::Modal;
use crate::ui::overlay::OverlayState;
use crate::ui::screen::Screen;
use crate::ui::transcript::LiveContent;
use pluto_tui::theme::Theme;
use pluto_tui::view::FrameBuilder;

#[cfg(test)]
use crate::ui::command::test_registry;

use pluto_tui::frame::Frame;
use pluto_tui::render::Region;

use pluto_tui::frame::CementPrefix;

#[derive(Debug, Clone)]
pub(crate) struct TrackedLayout {
    pub frame: Frame,
    pub history: TranscriptHistoryState,
    pub first_id_prefix: Option<CementPrefix>,
}

#[derive(Debug, Clone, Copy)]
enum TranscriptLayoutMode {
    Full,
    LiveOnly,
    Incremental(Option<TranscriptHistoryState>),
}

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
    layout_impl(
        screen,
        width,
        term_height,
        theme,
        registry,
        TranscriptLayoutMode::Full,
    )
    .frame
}

pub fn layout_live_with_registry(
    screen: &Screen,
    width: u16,
    term_height: u16,
    theme: &Theme,
    registry: &CommandRegistry,
) -> Frame {
    layout_impl(
        screen,
        width,
        term_height,
        theme,
        registry,
        TranscriptLayoutMode::LiveOnly,
    )
    .frame
}

pub(crate) fn layout_tracked_with_registry(
    screen: &Screen,
    width: u16,
    term_height: u16,
    theme: &Theme,
    registry: &CommandRegistry,
) -> TrackedLayout {
    layout_impl(
        screen,
        width,
        term_height,
        theme,
        registry,
        TranscriptLayoutMode::Full,
    )
}

fn layout_impl(
    screen: &Screen,
    width: u16,
    term_height: u16,
    theme: &Theme,
    registry: &CommandRegistry,
    mode: TranscriptLayoutMode,
) -> TrackedLayout {
    let width = width.max(1);
    let mut ctx = ViewContext::new(ViewEnv { screen, registry }, width, theme);

    let transcript = match mode {
        TranscriptLayoutMode::Full => TranscriptView::render_tracked(&mut ctx, None),
        TranscriptLayoutMode::Incremental(previous) => {
            TranscriptView::render_tracked(&mut ctx, previous)
        }
        TranscriptLayoutMode::LiveOnly => {
            let hints = TranscriptView::render_live_only(&mut ctx);
            crate::ui::components::transcript::TranscriptRender {
                hints,
                history: TranscriptHistoryState::default(),
                first_id_prefix: None,
            }
        }
    };

    compose_live_tail(
        &mut ctx,
        screen,
        width,
        term_height,
        theme,
        registry,
        transcript.hints,
    );

    let overlay_visible = screen.modals().overlay().is_some();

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

    TrackedLayout {
        frame: FrameBuilder::new().cement_live(cement_live).finish(ctx),
        history: transcript.history,
        first_id_prefix: transcript.first_id_prefix,
    }
}

/// Normalize live overflow once and format only history that has not already
/// been placed. An unsplittable live block may remain oversized; when the
/// cement attempt changes nothing, its first layout is already the final one.
pub(crate) fn normalize_tracked_with_registry(
    screen: &mut Screen,
    theme: &Theme,
    width: u16,
    term_height: u16,
    registry: &CommandRegistry,
    previous: Option<TranscriptHistoryState>,
) -> TrackedLayout {
    normalize_mode(
        screen,
        theme,
        width,
        term_height,
        registry,
        TranscriptLayoutMode::Incremental(previous),
    )
}

fn normalize_mode(
    screen: &mut Screen,
    theme: &Theme,
    width: u16,
    term_height: u16,
    registry: &CommandRegistry,
    mode: TranscriptLayoutMode,
) -> TrackedLayout {
    let mut next = layout_impl(screen, width, term_height, theme, registry, mode);
    if next.frame.cement_live {
        let item_count = screen.transcript().cemented().len();
        screen.cement_live_prefix();
        // Every successful cement transition appends at least one item. The
        // clipped activity path leaves this count unchanged, as does an
        // unsplittable Markdown block, so both retain the first layout pass.
        if screen.transcript().cemented().len() > item_count {
            next = layout_impl(screen, width, term_height, theme, registry, mode);
        }
    }
    next
}

/// Compose the live tail: the front modal or palette, then the pinned state
/// band, then the composer and status line. The band is budgeted against the
/// composer rather than estimated, so state chrome can never push the composer
/// off screen.
fn compose_live_tail(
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
    let (front_is_overlay, approval_is_front) = match screen.modals().top() {
        Some(Modal::Approval(_)) => {
            ApprovalView::render_with_cement_boundary(ctx, hints.cement_before_front_surface);
            (true, true)
        }
        Some(Modal::Overlay(overlay)) => {
            render_overlay(overlay, ctx);
            (true, false)
        }
        None => {
            PaletteView::render_with_cement_boundary(ctx, hints.cement_before_front_surface);
            (false, false)
        }
    };

    let compact_session_update = matches!(
        screen
            .transcript()
            .cemented()
            .last()
            .map(|item| &item.content),
        Some(LiveContent::SessionUpdate(_))
    );
    // A slash palette can remain behind a newly-arrived approval. It is not a
    // front surface in that state, so it must not suppress the band selected
    // by the same active-modal decision above.
    let palette_visible = !approval_is_front
        && screen
            .composer()
            .palette()
            .is_some_and(|palette| !palette.dismissed);
    let overlay_visible = screen.modals().overlay().is_some();
    let input_spacer = needs_input_spacer(
        screen.statusline_state().layout().shows_input_chrome(),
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
    // Separate transcript content from every state-band phase. Count the
    // boundary as part of the band so a short terminal drops both together
    // instead of sacrificing the composer.
    let band_gap_rows = usize::from(hints.live_activity || hints.state_band_boundary);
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
    if ctx.env.screen.statusline_state().layout().shows_status()
        || ctx.env.screen.auto_approve()
        || ctx.env.screen.context_state().is_compacting()
    {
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
    normalize_mode(
        screen,
        theme,
        width,
        term_height,
        registry,
        TranscriptLayoutMode::Full,
    )
    .frame
}

pub fn normalize_live_with_registry(
    screen: &mut Screen,
    theme: &Theme,
    width: u16,
    term_height: u16,
    registry: &CommandRegistry,
) -> Frame {
    normalize_mode(
        screen,
        theme,
        width,
        term_height,
        registry,
        TranscriptLayoutMode::LiveOnly,
    )
    .frame
}

#[cfg(test)]
mod tests {
    use super::{
        layout_tracked_with_registry, needs_input_spacer, normalize_tracked_with_registry,
    };
    use crate::ui::command::test_registry;
    use crate::ui::screen::Screen;
    use crate::ui::screen::test_api::ScreenTestExt;
    use crate::ui::transcript::{CementedItem, LiveContent};
    use pluto_tui::theme::Theme;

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

    /// A cache taken before the transcript shrank (`/clear`, compaction) names
    /// items that are gone: its cursor, its row total and its visible boundary
    /// all describe the longer transcript. Numbering a frame from that would
    /// describe a transcript that no longer exists, so the state is dropped
    /// and the transcript is laid out whole, as the canonical frame does.
    #[test]
    fn a_cache_taken_before_the_transcript_shrank_lays_it_out_whole() {
        let registry = test_registry();
        let theme = Theme::dark();
        let (width, height) = (80, 24);
        let mut screen = Screen::new();
        for (id, text) in [(1u64, "first settled row"), (2, "second settled row")] {
            screen
                .transcript_mut()
                .push_cemented_for_test(CementedItem::new(id, LiveContent::Echo(text.into())));
        }
        let stale = layout_tracked_with_registry(&screen, width, height, &theme, &registry).history;
        assert_eq!(stale.processed_items, 2);

        // The transcript shrinks under the cache.
        screen.transcript_mut().pop_cemented_for_test();

        let healed = normalize_tracked_with_registry(
            &mut screen,
            &theme,
            width,
            height,
            &registry,
            Some(stale),
        );
        let canonical = layout_tracked_with_registry(&screen, width, height, &theme, &registry);

        assert_eq!(
            healed.history, canonical.history,
            "the shrunken transcript was described by the stale cache"
        );
        assert_eq!(healed.frame.lines, canonical.frame.lines);
        assert!(healed.first_id_prefix.is_none());
    }
}
