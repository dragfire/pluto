//! `/permissions` overlay. Lists this workspace's persisted grants with a
//! search-as-you-type filter, mirroring the resume picker so the overlays read
//! as one interaction family.
//!
//! Enter revokes rather than selects, which is the one place this diverges
//! from its siblings — the hint line says so, because a list where Enter
//! deletes and every neighbouring list has Enter choose is worth spelling out.

use crate::ui::components::picker::{
    PickerChrome, PickerLegend, PickerRow, render_picker, render_unified_footer,
    render_unified_header, render_unified_message, render_unified_remaining, render_unified_row,
};
use crate::ui::components::{RegionView, ViewContext};
use crate::ui::filter_list::PAGE;

#[derive(Debug)]
pub struct PermissionsPickerView;

impl RegionView for PermissionsPickerView {
    fn render(&self, ctx: &mut ViewContext) {
        if ctx.env.screen.experiments().unified_pickers() {
            render_unified(ctx);
            return;
        }

        let Some(picker) = ctx.env.screen.permissions_picker() else {
            return;
        };
        let (indices, remaining) = picker.visible_indices(PAGE);
        let rows = indices
            .into_iter()
            .map(|index| {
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
                PickerRow::new(
                    format!(
                        "{marker} {} · {reason}expires in {}",
                        grant.summary(),
                        grant.expires_in
                    ),
                    selected,
                )
            })
            .collect();

        render_picker(
            ctx,
            PickerChrome {
                title: "Approvals saved for this project ",
                hint: "↑↓ navigate • Enter revoke • Esc close",
                // Two different empties: nothing saved at all, versus a filter
                // that hid everything. Telling them apart is the difference
                // between "I have no grants" and "my search was wrong".
                empty: if picker.is_empty() {
                    "  no saved approvals for this project"
                } else {
                    "  no approval matches that search"
                },
            },
            picker.search(),
            rows,
            remaining,
        );
    }
}

fn render_unified(ctx: &mut ViewContext) {
    let Some(picker) = ctx.env.screen.permissions_picker() else {
        return;
    };
    render_unified_header(
        ctx,
        "Approvals saved for this project ",
        picker.search(),
        PickerLegend::new("Enter revoke"),
    );

    let (indices, remaining) = picker.visible_indices(PAGE);
    if indices.is_empty() {
        // Preserve the distinction between an empty store and a query that
        // hid existing rows; only this surface owns that fact.
        render_unified_message(
            ctx,
            if picker.is_empty() {
                "  no saved approvals for this project"
            } else {
                "  no approval matches that search"
            },
        );
    } else {
        for index in indices {
            let grant = &picker.grants()[index];
            let reason = match &grant.reason {
                Some(reason) => format!("{reason} · "),
                None => String::new(),
            };
            render_unified_row(
                ctx,
                format!(
                    "{} · {reason}expires in {}",
                    grant.summary(),
                    grant.expires_in
                ),
                picker.is_selected_grant(index),
                false,
            );
        }
        render_unified_remaining(ctx, remaining);
    }

    render_unified_footer(ctx);
}
