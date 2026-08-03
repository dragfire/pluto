//! Hierarchical slash-command palette region: dropdown rows plus the behavior
//! that navigates and selects from it. Stateless view over
//! `Screen::palette()`; all mutation goes through `Screen`'s palette methods.

use unicode_width::UnicodeWidthStr;

use crate::theme::Theme;
use crate::ui::command::CommandNode;
use crate::ui::components::text::{split_at_width, styled, truncate_plain};
use crate::ui::components::{Behavior, View, ViewContext};
use crate::ui::contract::{Key, UiEffect};
use crate::ui::model::Screen;
use crate::ui::render::{Attributes, RenderLine};
use crate::ui::view::Region;

/// Renders the open slash-command palette, one candidate per row, or `[]` when
/// the palette is closed. The selected row is reversed-video; its marker `▸ `
/// and name are `theme.user`, the summary `theme.muted`. Zero matches renders a
/// single muted "no matching command" row. Every visible palette also ends in
/// a non-selectable navigation footer.
pub struct PaletteView;

impl View for PaletteView {
    fn render(&self, ctx: &mut ViewContext) {
        for row in render_palette(ctx.screen, ctx.width, ctx.theme) {
            ctx.push_line(row);
        }
    }
}

fn render_palette(screen: &Screen, width: u16, theme: &Theme) -> Vec<RenderLine> {
    let Some(palette) = screen.palette() else {
        return Vec::new();
    };
    if palette.dismissed {
        return Vec::new();
    }
    let max_width = width as usize;
    let candidates = screen.palette_candidates();

    if candidates.is_empty() {
        let row = truncate_plain("  no matching command", max_width);
        return vec![
            RenderLine {
                region: Region::Palette,
                spans: vec![styled(&row, theme.muted)],
                cement_id: None,
                attributes: Attributes::default(),
            },
            palette_footer(max_width, theme),
        ];
    }

    // Widest candidate name, so summaries start at a common column.
    let name_width = candidates
        .iter()
        .map(|command| UnicodeWidthStr::width(command.name()))
        .max()
        .unwrap_or(0);

    candidates
        .iter()
        .enumerate()
        .map(|(index, command)| {
            palette_row(
                index == palette.selected,
                command,
                name_width,
                max_width,
                theme,
            )
        })
        .chain(std::iter::once(palette_footer(max_width, theme)))
        .collect()
}

fn palette_footer(width: usize, theme: &Theme) -> RenderLine {
    let text = truncate_plain(
        "↑↓ move  →/Enter open  ← back  Tab complete  Esc close",
        width,
    );
    RenderLine {
        region: Region::Palette,
        spans: vec![styled(&text, theme.muted)],
        cement_id: None,
        attributes: Attributes::default(),
    }
}

/// Render one palette candidate row. Colors the marker+name `theme.user` and
/// the summary `theme.muted`, truncating the composed plain text to `width`
/// (with a trailing `…`) so the row is exactly one terminal line wide. The
/// selected row carries a line-level reverse attribute (handled by the
/// encoder), not per-span attributes.
fn palette_row(
    selected: bool,
    command: &CommandNode,
    name_width: usize,
    width: usize,
    theme: &Theme,
) -> RenderLine {
    let marker = if selected { "▸ " } else { "  " };
    let name = format!("{}{:<name_width$}", marker, command.name());
    let name_segment = format!("{name}  ");
    let name_seg_width = UnicodeWidthStr::width(name_segment.as_str());

    let plain = format!("{name_segment}{}", command.summary());
    let truncated = truncate_plain(&plain, width);

    let spans = if UnicodeWidthStr::width(truncated.as_str()) <= name_seg_width {
        // Truncation cut into the name itself: everything left is name-colored.
        vec![styled(&truncated, theme.user)]
    } else {
        let (name_part, summary_part) = split_at_width(&truncated, name_seg_width);
        let mut spans = vec![styled(&name_part, theme.user)];
        if !summary_part.is_empty() {
            spans.push(styled(&summary_part, theme.muted));
        }
        spans
    };

    RenderLine {
        region: Region::Palette,
        spans,
        cement_id: None,
        // Selected rows are reversed; the encoder wraps the whole line.
        attributes: if selected {
            Attributes {
                reverse: true,
                ..Default::default()
            }
        } else {
            Attributes::default()
        },
    }
}

/// Navigates and selects within the hierarchical palette. Enter/Right opens a
/// group; Left returns to the root; Tab completes leaves only.
pub struct PaletteBehavior;

impl Behavior for PaletteBehavior {
    fn handle(&mut self, key: Key, screen: &mut Screen) -> Vec<UiEffect> {
        match key {
            Key::Up => {
                screen.palette_up();
                Vec::new()
            }
            Key::Down => {
                screen.palette_down();
                Vec::new()
            }
            Key::Esc => {
                screen.palette_dismiss();
                Vec::new()
            }
            Key::Left => {
                screen.palette_left();
                Vec::new()
            }
            Key::Right => {
                screen.palette_enter();
                Vec::new()
            }
            Key::Tab => {
                if let Some(command) = screen.palette_selected_command()
                    && !command.is_group()
                {
                    let prefix = screen
                        .palette()
                        .and_then(|palette| palette.path.first().copied())
                        .map(|group| format!("{group} "))
                        .unwrap_or_default();
                    screen.set_input(format!("/{prefix}{} ", command.name()));
                    screen.palette_dismiss();
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }
}
