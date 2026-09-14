use pluto_engine::config::ReasoningEffort;

use crate::ui::components::picker::{
    PickerLegend, render_unified_footer, render_unified_header, render_unified_message,
    render_unified_remaining, render_unified_row,
};
use crate::ui::components::{RegionView, ViewContext};
use crate::ui::model_picker::ModelPickerState;
use crate::ui::screen::Screen;
use crate::ui::screen::model_refresh::{RefreshSnapshot, RowChange};
use pluto_tui::render::{Attributes, Region, Span};
use pluto_tui::text::{styled, truncate_plain};
use unicode_width::UnicodeWidthStr;

/// Marks a provider tab whose last refresh failed. ASCII on purpose: the tab
/// row is the one line here that must survive a terminal with no glyph
/// coverage, and an unrenderable marker is worse than a plain one.
const FAILED_MARKER: &str = " !";

/// Least gap between the provider tabs and the freshness text sharing their
/// row. Below this they read as one run-on label, so the freshness is dropped
/// instead — the tabs are the control, and they win the space.
const TAB_STATUS_GAP: usize = 2;

#[derive(Debug)]
pub struct ModelPickerView;

impl RegionView for ModelPickerView {
    fn render(&self, ctx: &mut ViewContext) {
        let Some(picker) = ctx
            .env
            .screen
            .modals()
            .overlay()
            .and_then(crate::ui::overlay::OverlayState::model_picker_ref)
        else {
            return;
        };
        let width = ctx.width as usize;
        let legend = PickerLegend::new("Enter save")
            .before_navigation("Tab/Shift+Tab provider")
            .after_enter("Alt+S session");
        render_unified_header(ctx, "Select a model ", picker.search(), legend);

        let mut tabs = Vec::new();
        for (index, provider) in picker.providers().iter().enumerate() {
            if index > 0 {
                tabs.push(styled("  ", ctx.theme.muted));
            }
            let failed = picker
                .refresh()
                .provider(provider)
                .is_some_and(|freshness| freshness.failure().is_some());
            let label = format!(" {provider}{} ", if failed { FAILED_MARKER } else { "" });
            tabs.push(if index == picker.provider_index() {
                Span::styled(
                    label,
                    pluto_tui::render::Style {
                        foreground: Some(ctx.theme.foreground),
                        attributes: Attributes {
                            reverse: true,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
            } else if failed {
                styled(&label, ctx.theme.error)
            } else {
                styled(&label, ctx.theme.muted)
            });
        }
        // Freshness rides the tab row rather than owning a line of its own.
        // The tabs already name the provider it describes, and the two lines
        // this replaces — a fixed key hint and a result sentence — were
        // indistinguishable from each other and cost two rows permanently.
        let tabs_width =
            UnicodeWidthStr::width(tabs.iter().map(Span::text).collect::<String>().as_str());
        let status = refresh_status(picker, ctx.env.screen);
        let status_width = UnicodeWidthStr::width(status.as_str());
        if tabs_width + TAB_STATUS_GAP + status_width <= width {
            tabs.push(styled(
                &" ".repeat(width - tabs_width - status_width),
                ctx.theme.muted,
            ));
            tabs.push(styled(&status, ctx.theme.muted));
            ctx.push(Region::Palette, tabs, None);
        } else if tabs_width <= width {
            ctx.push(Region::Palette, tabs, None);
        } else {
            let tabs_text = tabs.iter().map(Span::text).collect::<String>();
            ctx.push_plain(Region::Palette, truncate_plain(&tabs_text, width), None);
        }

        if let Some(news) = refresh_news(picker.refresh()) {
            ctx.push_plain(
                Region::Palette,
                truncate_plain(&format!("  {news}"), width),
                None,
            );
        }
        if ctx.env.screen.model_refresh().no_longer_listed() {
            ctx.push_plain(
                Region::Palette,
                truncate_plain(
                    &format!(
                        "  Current model {} · No longer listed; existing session binding retained",
                        ctx.env.screen.selection().model()
                    ),
                    width,
                ),
                None,
            );
        }

        let (indices, remaining) = picker.visible_indices(8);
        if indices.is_empty() {
            render_unified_message(
                ctx,
                if picker.models().is_empty() {
                    "  no models yet — run /provider add to configure one"
                } else {
                    "  no matching models"
                },
            );
        } else {
            for index in indices {
                let model = &picker.models()[index];
                let selected = picker.is_selected_model(index);
                let current = model.id == ctx.env.screen.selection().model();
                let current_marker = if current { " ← current" } else { "" };
                // The refresh delta annotates the rows it produced instead of
                // being summed into "3 added" on a line of its own: a count is
                // not selectable, and these rows are.
                let change_marker = match picker.refresh().change(&model.id) {
                    Some(RowChange::Added) => " NEW",
                    Some(RowChange::Changed) => " CHANGED",
                    None => "",
                };
                render_unified_row(
                    ctx,
                    format!(
                        "{:<32} {:<12} {}{current_marker}{change_marker}",
                        model.display_name,
                        model.provider,
                        model.tool_support_label()
                    ),
                    selected,
                    current,
                );
            }
            render_unified_remaining(ctx, remaining);
        }

        ctx.push_plain(Region::Palette, "", None);
        let options = picker.effort_options();
        let mut effort = vec![styled("Thinking  ", ctx.theme.muted)];
        if options.len() > 1 {
            effort.push(styled("(←→ to switch)  ", ctx.theme.muted));
        }
        for option in options {
            let label = option.map_or("Off", ReasoningEffort::as_str);
            effort.push(if picker.is_selected_effort(option) {
                Span::styled(
                    format!("[ {label} ] "),
                    pluto_tui::render::Style {
                        foreground: Some(ctx.theme.status),
                        attributes: Attributes {
                            bold: true,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
            } else {
                styled(&format!(" {label} "), ctx.theme.foreground)
            });
        }
        let effort_text = effort.iter().map(Span::text).collect::<String>();
        if UnicodeWidthStr::width(effort_text.as_str()) <= width {
            ctx.push(Region::Palette, effort, None);
        } else {
            ctx.push_plain(Region::Palette, truncate_plain(&effort_text, width), None);
        }
        render_unified_footer(ctx);
    }
}

/// The right-hand end of the tab row: how fresh the selected provider is, and
/// the key that changes that.
///
/// The age is computed here, from a timestamp and the screen's clock, rather
/// than stored as a sentence when the refresh landed. A stored "just now"
/// stayed on screen for the rest of the session — a picker reopened an hour
/// later replayed it verbatim.
fn refresh_status(picker: &ModelPickerState, screen: &Screen) -> String {
    if picker.refreshing() {
        return "refreshing…".to_string();
    }
    let Some(provider) = picker.providers().get(picker.provider_index()) else {
        return "^R refresh".to_string();
    };
    // "All" spans providers whose ages differ, and the oldest of them is not a
    // fact about any single tab. The per-tab markers carry that instead.
    if provider == "All" {
        return "^R refresh all".to_string();
    }
    let freshness = picker.refresh().provider(provider);
    // A failure does not erase the age: the rows on screen still came from the
    // last enumeration that worked, and that is what the age dates. The `!` on
    // the tab and the line below say the attempt failed.
    let key = match freshness {
        Some(freshness) if freshness.failure().is_some() => "^R retry",
        _ => "^R refresh",
    };
    match freshness.and_then(|freshness| freshness.age_secs(screen.model_refresh().now_unix())) {
        Some(age) => format!("{} · {key}", format_age(age)),
        None => format!("never refreshed · {key}"),
    }
}

/// The one line the picker still spends on the last refresh — and only for
/// what a row cannot show. Additions and updates mark their own rows; a
/// removal has no row left, a rejected entry never got one, and a failure has
/// to be stated. A refresh that changed nothing says nothing: that is the
/// common case, and spending a permanent line on `0 added, 0 changed, 0 removed`
/// buys the reader nothing.
fn refresh_news(refresh: &RefreshSnapshot) -> Option<String> {
    let mut parts = Vec::new();
    for (provider, freshness) in refresh.failures() {
        let reason = freshness.failure().unwrap_or("unknown error");
        parts.push(match freshness.cached_models() {
            0 => format!("{provider}: refresh failed: {reason} · no cached models remain"),
            1 => format!("{provider}: refresh failed: {reason} · 1 cached model still listed"),
            cached => {
                format!(
                    "{provider}: refresh failed: {reason} · {cached} cached models still listed"
                )
            }
        });
    }
    match refresh.removed() {
        0 => {}
        1 => parts.push("1 model is no longer offered".to_string()),
        removed => parts.push(format!("{removed} models are no longer offered")),
    }
    match refresh.rejected() {
        0 => {}
        1 => parts.push("1 entry was rejected as malformed".to_string()),
        rejected => parts.push(format!("{rejected} entries were rejected as malformed")),
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// A coarse age, because the reader is deciding whether to press refresh, not
/// timing anything. Rounds down so a catalog never claims to be fresher than
/// it is.
fn format_age(seconds: u64) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    match seconds {
        seconds if seconds < MINUTE => "just now".to_string(),
        seconds if seconds < HOUR => format!("{}m ago", seconds / MINUTE),
        seconds if seconds < DAY => format!("{}h ago", seconds / HOUR),
        seconds => format!("{}d ago", seconds / DAY),
    }
}

#[cfg(test)]
mod tests {
    use super::format_age;

    /// Each unit boundary, from both sides. The arms are ordered ranges over
    /// one value, which is the shape where a `<` that should be `<=` — or a
    /// division by the neighbouring constant — changes one input and no other,
    /// so only the edges can catch it.
    #[test]
    fn age_changes_unit_exactly_at_each_boundary() {
        assert_eq!(format_age(0), "just now");
        assert_eq!(format_age(59), "just now");
        assert_eq!(format_age(60), "1m ago");
        assert_eq!(format_age(119), "1m ago");
        assert_eq!(format_age(3599), "59m ago");
        assert_eq!(format_age(3600), "1h ago");
        assert_eq!(format_age(86_399), "23h ago");
        assert_eq!(format_age(86_400), "1d ago");
        assert_eq!(format_age(90 * 86_400), "90d ago");
    }
}
