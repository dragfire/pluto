//! `/permissions` overlay. Lists this workspace's persisted grants with a
//! search-as-you-type filter, mirroring the resume picker so the overlays read
//! as one interaction family.
//!
//! Enter revokes rather than selects, which is the one place this diverges
//! from its siblings — the hint line says so, because a list where Enter
//! deletes and every neighbouring list has Enter choose is worth spelling out.

use crate::ui::components::{RegionView, ViewContext};
use pluto_tui::render::{Attributes, Region, RenderLine};
use pluto_tui::text::{styled, truncate_plain};

#[derive(Debug)]
pub struct PermissionsPickerView;

impl RegionView for PermissionsPickerView {
    fn render(&self, ctx: &mut ViewContext) {
        let Some(picker) = ctx.env.screen.permissions_picker() else {
            return;
        };
        let width = ctx.width as usize;
        ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);
        let search_hint = if picker.search().is_empty() {
            styled("(type to search)", ctx.theme.muted)
        } else {
            styled(&format!("/{}", picker.search()), ctx.theme.status)
        };
        ctx.push(
            Region::Palette,
            vec![
                styled("Approvals saved for this project ", ctx.theme.status),
                search_hint,
            ],
            None,
        );
        ctx.push_plain(
            Region::Palette,
            truncate_plain("↑↓ navigate • Enter revoke • Esc close", width),
            None,
        );
        ctx.push_plain(Region::Palette, "", None);

        let (indices, remaining) = picker.visible_indices(8);
        if indices.is_empty() {
            // Two different empties: nothing saved at all, versus a filter
            // that hid everything. Telling them apart is the difference
            // between "I have no grants" and "my search was wrong".
            let message = if picker.is_empty() {
                "  no saved approvals for this project"
            } else {
                "  no approval matches that search"
            };
            ctx.push_plain(Region::Palette, message, None);
        } else {
            for index in indices {
                let grant = &picker.grants()[index];
                let selected = picker.is_selected_grant(index);
                let marker = if selected { "›" } else { " " };
                // The reason is a segment only when there is one worth reading,
                // so the routine rows stay short enough for the expiry to
                // survive truncation at narrow widths.
                let reason = match &grant.reason {
                    Some(reason) => format!("{reason} · "),
                    None => String::new(),
                };
                let row = format!(
                    "{marker} {} · {reason}expires in {}",
                    grant.summary(),
                    grant.expires_in
                );
                ctx.push_line(RenderLine {
                    region: Region::Palette,
                    spans: vec![styled(
                        &truncate_plain(&row, width),
                        if selected {
                            ctx.theme.status
                        } else {
                            ctx.theme.foreground
                        },
                    )],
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
            if remaining > 0 {
                ctx.push_plain(Region::Palette, format!("▼ {remaining} more"), None);
            }
        }

        ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);
    }
}
