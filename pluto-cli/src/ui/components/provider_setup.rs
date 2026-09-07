//! Rendering for the `/provider add` setup overlay.

use crate::ui::components::{RegionView, ViewContext};
use crate::ui::overlay::OverlayState;
use crate::ui::provider_setup::SetupStep;
use pluto_tui::render::{Attributes, Region, RenderLine};
use pluto_tui::text::{styled, truncate_plain};

#[derive(Debug)]
pub struct ProviderSetupView;

impl RegionView for ProviderSetupView {
    fn render(&self, ctx: &mut ViewContext) {
        let Some(setup) = ctx
            .env
            .screen
            .modals()
            .overlay()
            .and_then(OverlayState::provider_setup_ref)
        else {
            return;
        };
        let width = ctx.width as usize;
        ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);

        match setup.step() {
            SetupStep::ChooseProvider => render_provider_list(ctx),
            SetupStep::EnterKey => render_key_entry(ctx),
            SetupStep::Working => render_working(ctx),
        }

        if let Some(error) = setup.error() {
            ctx.push_line(RenderLine {
                region: Region::Palette,
                spans: vec![styled(
                    &truncate_plain(&format!("  error: {error}"), width),
                    ctx.theme.error,
                )],
                cement_id: None,
                attributes: Attributes::default(),
            });
        }
        ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);
    }
}

fn render_provider_list(ctx: &mut ViewContext) {
    let Some(setup) = ctx
        .env
        .screen
        .modals()
        .overlay()
        .and_then(OverlayState::provider_setup_ref)
    else {
        return;
    };
    let width = ctx.width as usize;
    ctx.push_plain(Region::Palette, "Add a provider", None);
    ctx.push_plain(
        Region::Palette,
        truncate_plain("↑↓ choose • Enter continue • Esc cancel", width),
        None,
    );
    ctx.push_plain(Region::Palette, "", None);

    if setup.providers().is_empty() {
        ctx.push_plain(Region::Palette, "  no providers available", None);
        return;
    }

    for (index, provider) in setup.providers().iter().enumerate() {
        let selected = setup.is_selected(index);
        let suffix = if provider.configured {
            " (configured)"
        } else {
            ""
        };
        let row = format!(
            "{} {} — {}{}",
            if selected { "›" } else { " " },
            provider.name,
            provider.description,
            suffix
        );
        let foreground = if provider.configured {
            ctx.theme.muted
        } else if selected {
            ctx.theme.status
        } else {
            ctx.theme.foreground
        };
        ctx.push_line(RenderLine {
            region: Region::Palette,
            spans: vec![styled(&truncate_plain(&row, width), foreground)],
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
}

fn render_key_entry(ctx: &mut ViewContext) {
    let Some(setup) = ctx
        .env
        .screen
        .modals()
        .overlay()
        .and_then(OverlayState::provider_setup_ref)
    else {
        return;
    };
    let width = ctx.width as usize;
    let Some(provider) = setup.selected_provider() else {
        return;
    };
    ctx.push_plain(
        Region::Palette,
        truncate_plain(&format!("Add {}", provider.name), width),
        None,
    );
    let prefix = "API key: ";
    let cursor = "▌";
    if width < prefix.chars().count() + cursor.chars().count() {
        ctx.push_plain(
            Region::Palette,
            truncate_plain(&format!("{prefix}{cursor}"), width),
            None,
        );
        return;
    }
    let mask_width = width
        .saturating_sub(prefix.chars().count())
        .saturating_sub(cursor.chars().count());
    let mask = truncate_plain(&setup.masked_key(), mask_width);
    ctx.push(
        Region::Palette,
        vec![
            styled(prefix, ctx.theme.status),
            styled(&mask, ctx.theme.foreground),
            styled(cursor, ctx.theme.status),
        ],
        None,
    );
    ctx.push_plain(
        Region::Palette,
        truncate_plain("Enter save • Backspace erase • Esc back", width),
        None,
    );
}

fn render_working(ctx: &mut ViewContext) {
    let Some(setup) = ctx
        .env
        .screen
        .modals()
        .overlay()
        .and_then(OverlayState::provider_setup_ref)
    else {
        return;
    };
    let width = ctx.width as usize;
    let name = setup
        .selected_provider()
        .map_or("provider", |provider| provider.name.as_str());
    ctx.push_plain(
        Region::Palette,
        truncate_plain(&format!("Adding {name}…"), width),
        None,
    );
    ctx.push_plain(
        Region::Palette,
        truncate_plain("Checking the credential and syncing its catalog…", width),
        None,
    );
    ctx.push_plain(Region::Palette, "Esc close", None);
}
