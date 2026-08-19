//! The chrome every list picker draws around its rows.
//!
//! `/agent`, `/resume` and `/permissions` each rendered their own rule line,
//! title, search hint, key hint, empty state, row styling and "N more" footer.
//! Those were the same ~55 lines three times over, and the overlays are meant
//! to read as one interaction family — a divergence between them was a bug that
//! only a human comparing two screenshots would notice.
//!
//! What is left in each view is the part that genuinely differs: its labels and
//! how one row is worded.

use crate::ui::components::ViewContext;
use pluto_tui::render::{Attributes, Region, RenderLine};
use pluto_tui::text::{styled, truncate_plain};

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
    let search_hint = if search.is_empty() {
        styled("(type to search)", ctx.theme.muted)
    } else {
        styled(&format!("/{search}"), ctx.theme.status)
    };
    ctx.push(
        Region::Palette,
        vec![styled(chrome.title, ctx.theme.status), search_hint],
        None,
    );
    ctx.push_plain(Region::Palette, truncate_plain(chrome.hint, width), None);
    ctx.push_plain(Region::Palette, "", None);

    if rows.is_empty() {
        ctx.push_plain(Region::Palette, chrome.empty, None);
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
            ctx.push_plain(Region::Palette, format!("▼ {remaining} more"), None);
        }
    }

    ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);
}
