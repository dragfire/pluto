//! The chrome every list picker draws around its rows.
//!
//! `/agent`, `/resume` and `/permissions` each rendered their own rule line,
//! title, search hint, key hint, empty state, row styling and "N more" footer.
//! Those were the same ~55 lines three times over, and the overlays are meant
//! to read as one interaction family — a divergence between them was a bug that
//! only a human comparing two screenshots would notice.
//!
//! What is left in each view is the part that genuinely differs: its labels and
//! how one row is worded. The legacy renderer remains below because
//! `unified-pickers` is a runtime experiment: its wide-path layout remains
//! independent while both paths share the width bound required by repaint.

use crate::ui::command::{AvailabilityReason, CommandAvailability};
use crate::ui::components::ViewContext;
use unicode_width::UnicodeWidthStr;
use pluto_tui::render::{Attributes, Region, RenderLine};
use pluto_tui::text::{styled, truncate_plain};

/// The marker identifies the row Enter will act on. `▸` is deliberately not
/// reused here: in the grouped palette it means that a row opens a second
/// stage, and one glyph must not carry both meanings on the same line.
pub const SELECTED_MARKER: &str = "›";

/// The common keyboard language for an experimental picker.
///
/// The Enter action and any extra axis remain local to a surface. Navigation,
/// separators, and dismissal are intentionally not configurable: those are
/// the interaction family this component owns.
#[derive(Debug, Clone, Copy)]
pub struct PickerLegend<'a> {
    before_navigation: Option<&'a str>,
    enter: &'a str,
    after_enter: Option<&'a str>,
}

impl<'a> PickerLegend<'a> {
    pub const fn new(enter: &'a str) -> Self {
        Self {
            before_navigation: None,
            enter,
            after_enter: None,
        }
    }

    pub const fn before_navigation(mut self, value: &'a str) -> Self {
        self.before_navigation = Some(value);
        self
    }

    pub const fn after_enter(mut self, value: &'a str) -> Self {
        self.after_enter = Some(value);
        self
    }
}

/// Render the canonical legend without deciding what the surface's Enter key
/// means. The palette can say `→/Enter open`; a model picker can name its tab
/// and save keys; neither gets to rename movement or Escape.
pub fn unified_legend(legend: PickerLegend<'_>) -> String {
    let mut segments = Vec::with_capacity(5);
    if let Some(before_navigation) = legend.before_navigation {
        segments.push(before_navigation.to_string());
    }
    segments.push("↑↓ navigate".to_string());
    segments.push(legend.enter.to_string());
    if let Some(after_enter) = legend.after_enter {
        segments.push(after_enter.to_string());
    }
    segments.push("Esc cancel".to_string());
    segments.join(" • ")
}

/// Render a picker title and its search state without allowing either to write
/// past the picker column. Both render paths use this: a legacy picker is still
/// a live, variable-height region and must satisfy the repaint invariant.
pub fn render_picker_title(ctx: &mut ViewContext, title: &str, search: &str) {
    let width = ctx.width as usize;
    let search_text = if search.is_empty() {
        "(type to search)".to_string()
    } else {
        format!("/{search}")
    };
    let search_color = if search.is_empty() {
        ctx.theme.muted
    } else {
        ctx.theme.status
    };
    let title_width = UnicodeWidthStr::width(title);
    if title_width >= width {
        ctx.push(
            Region::Palette,
            vec![styled(&truncate_plain(title, width), ctx.theme.status)],
            None,
        );
        return;
    }

    let search = truncate_plain(&search_text, width.saturating_sub(title_width));
    let mut spans = vec![styled(title, ctx.theme.status)];
    if !search.is_empty() {
        spans.push(styled(&search, search_color));
    }
    ctx.push(Region::Palette, spans, None);
}

/// Draw the rule, search title, and common legend at the top of a unified
/// picker. Provider tabs and thinking-effort controls deliberately render in
/// their model view between this header and the rows; they are not picker
/// chrome and turning them into generic flags would couple unrelated surfaces.
pub fn render_unified_header(
    ctx: &mut ViewContext,
    title: &str,
    search: &str,
    legend: PickerLegend<'_>,
) {
    let width = ctx.width as usize;
    ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);
    render_picker_title(ctx, title, search);
    ctx.push_plain(
        Region::Palette,
        truncate_plain(&unified_legend(legend), width),
        None,
    );
    ctx.push_plain(Region::Palette, "", None);
}

/// Draw one unified selectable row. Content remains surface-local, while the
/// selection marker and tint stay common. A current row retains its identity
/// even after the highlight moves away from it.
pub fn render_unified_row(
    ctx: &mut ViewContext,
    text: impl AsRef<str>,
    selected: bool,
    current: bool,
) {
    let width = ctx.width as usize;
    let marker = if selected { SELECTED_MARKER } else { " " };
    let row = format!("{marker} {}", text.as_ref());
    let color = match (selected, current) {
        (true, _) => ctx.theme.status,
        (false, true) => ctx.theme.tool_result,
        (false, false) => ctx.theme.foreground,
    };
    ctx.push_line(RenderLine {
        region: Region::Palette,
        spans: vec![styled(&truncate_plain(&row, width), color)],
        cement_id: None,
        attributes: if selected {
            Attributes {
                reverse: true,
                ..Default::default()
            }
        } else {
            Attributes::default()
        },
    });
}

/// Draw an ordinary informational line inside a unified picker.
pub fn render_unified_message(ctx: &mut ViewContext, text: impl AsRef<str>) {
    ctx.push_plain(
        Region::Palette,
        truncate_plain(text.as_ref(), ctx.width as usize),
        None,
    );
}

/// Draw the page remainder after rows, when there is one.
pub fn render_unified_remaining(ctx: &mut ViewContext, remaining: usize) {
    if remaining > 0 {
        ctx.push_plain(
            Region::Palette,
            truncate_plain(&format!("▼ {remaining} more"), ctx.width as usize),
            None,
        );
    }
}

/// Close the common picker chrome after any surface-specific footer rows.
pub fn render_unified_footer(ctx: &mut ViewContext) {
    let width = ctx.width as usize;
    ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);
}

/// The wording belongs to the renderer; state carries the typed reason so a
/// command's availability never depends on the current visual vocabulary.
pub fn availability_reason(reason: AvailabilityReason) -> &'static str {
    match reason {
        AvailabilityReason::AgentSwitchWaitsForTurn => "queued until this turn ends",
        AvailabilityReason::TurnInProgress => "unavailable while a turn is running",
        AvailabilityReason::CancellationInProgress => "unavailable while cancellation finishes",
    }
}

/// The availability marker is shared by palette and list rows. `Available`
/// gets no decoration, while the reason replaces the normal summary.
pub fn availability_marker(availability: CommandAvailability) -> Option<&'static str> {
    match availability {
        CommandAvailability::Available => None,
        CommandAvailability::Deferred(_) => Some("⏸"),
        CommandAvailability::Refused(_) => Some("✕"),
    }
}

/// The per-picker labels.
pub struct PickerChrome<'a> {
    /// Leading text of the title line; the live search query follows it.
    pub title: &'a str,
    /// The key legend, e.g. `↑↓ navigate • Enter resume • Esc cancel`.
    pub hint: &'a str,
    /// Shown in place of the rows when nothing is listed. Pickers that can tell
    /// "nothing exists" from "the filter hid everything" choose between the two
    /// wordings before calling; the distinction is theirs to make, since only
    /// they know whether an unfiltered list would have been empty too.
    pub empty: &'a str,
}

/// One already-worded row.
pub struct PickerRow {
    pub text: String,
    /// The highlighted row: reverse video, and it is what Enter acts on.
    pub selected: bool,
    /// The row describing what is already active — the running session, the
    /// current agent. Tinted when it is not also the selection, so "where I am"
    /// stays visible while "what I am about to choose" moves.
    pub current: bool,
}

impl PickerRow {
    pub fn new(text: String, selected: bool) -> Self {
        Self {
            text,
            selected,
            current: false,
        }
    }

    pub fn current(mut self, current: bool) -> Self {
        self.current = current;
        self
    }
}

/// Draw a picker: rule, title with the live query, key hint, rows, footer, rule.
///
/// `remaining` is how many rows matched the filter but did not fit, as reported
/// by `FilterList::visible_indices`.
pub fn render_picker(
    ctx: &mut ViewContext,
    chrome: PickerChrome<'_>,
    search: &str,
    rows: Vec<PickerRow>,
    remaining: usize,
) {
    let width = ctx.width as usize;
    ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);
    render_picker_title(ctx, chrome.title, search);
    ctx.push_plain(Region::Palette, truncate_plain(chrome.hint, width), None);
    ctx.push_plain(Region::Palette, "", None);

    if rows.is_empty() {
        ctx.push_plain(Region::Palette, truncate_plain(chrome.empty, width), None);
    } else {
        for row in rows {
            let color = match (row.selected, row.current) {
                (true, _) => ctx.theme.status,
                (false, true) => ctx.theme.tool_result,
                (false, false) => ctx.theme.foreground,
            };
            ctx.push_line(RenderLine {
                region: Region::Palette,
                spans: vec![styled(&truncate_plain(&row.text, width), color)],
                cement_id: None,
                attributes: if row.selected {
                    Attributes {
                        reverse: true,
                        ..Default::default()
                    }
                } else {
                    Attributes::default()
                },
            });
        }
        if remaining > 0 {
            ctx.push_plain(
                Region::Palette,
                truncate_plain(&format!("▼ {remaining} more"), width),
                None,
            );
        }
    }

    ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);
}
