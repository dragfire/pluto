//! Hierarchical slash-command palette.

use unicode_width::UnicodeWidthStr;

use crate::ui::command::{ArgumentSchema, CommandRegistry, CompletionItem};
use crate::ui::components::{Behavior, TranscriptHints, View, ViewContext, ViewEnv};
use crate::ui::contract::{Key, UiEffect};
use crate::ui::model::Screen;
use pluto_tui::render::{Attributes, Region, RenderLine};
use pluto_tui::text::{split_at_width, styled, truncate_plain};
use pluto_tui::theme::Theme;

pub struct PaletteView;

impl<'state> View<ViewEnv<'state>, TranscriptHints> for PaletteView {
    fn render(&self, ctx: &mut ViewContext<'_, 'state>) {
        let rows = render_palette(ctx.state.screen, ctx.state.registry, ctx.width, ctx.theme);
        if rows.is_empty() {
            return;
        }
        // Palette choices are a live control surface, not continuation text.
        // Give them one row of air after durable transcript content, while the
        // composer itself remains attached to the palette footer.
        if matches!(ctx.lines.last(), Some(line) if line.region == Region::Cement) {
            ctx.push_plain(Region::Palette, "", None);
        }
        ctx.push_line(palette_top_rule(ctx.width, ctx.theme));
        for row in rows {
            ctx.push_line(row);
        }
    }
}

fn render_palette(
    screen: &Screen,
    registry: &CommandRegistry,
    width: u16,
    theme: &Theme,
) -> Vec<RenderLine> {
    let Some(palette) = screen.palette() else {
        return Vec::new();
    };
    if palette.dismissed {
        return Vec::new();
    }
    let max_width = width as usize;
    if palette.statusline_editor {
        let mut lines = screen
            .statusline_order()
            .enumerate()
            .map(|(index, status)| {
                let marker = if index == palette.selected {
                    "▸"
                } else {
                    " "
                };
                let check = if screen.statusline_visible(status) {
                    "x"
                } else {
                    " "
                };
                let text =
                    truncate_plain(&format!("{marker} [{check}] {}", status.label()), max_width);
                RenderLine {
                    region: Region::Palette,
                    spans: vec![styled(&text, theme.user)],
                    cement_id: None,
                    attributes: if index == palette.selected {
                        Attributes {
                            reverse: true,
                            ..Default::default()
                        }
                    } else {
                        Attributes::default()
                    },
                }
            })
            .collect::<Vec<_>>();
        lines.push(palette_footer_text(
            max_width,
            theme,
            "↑↓ move  Shift+↑↓ reorder  Space toggle  Enter apply  Esc close",
        ));
        return lines;
    }
    let candidates = screen.palette_candidates_with_registry(registry);
    let mut lines = Vec::new();
    if let Some(error) = screen.command_error() {
        let row = truncate_plain(&format!("  error: {error}"), max_width);
        lines.push(RenderLine {
            region: Region::Palette,
            spans: vec![styled(&row, theme.error)],
            cement_id: None,
            attributes: Attributes::default(),
        });
    }
    if candidates.is_empty() {
        let row = truncate_plain("  no matching command", max_width);
        lines.push(RenderLine {
            region: Region::Palette,
            spans: vec![styled(&row, theme.muted)],
            cement_id: None,
            attributes: Attributes::default(),
        });
    } else {
        let name_width = candidates
            .iter()
            .map(|item| UnicodeWidthStr::width(item_name(registry, item).as_str()))
            .max()
            .unwrap_or(0);
        lines.extend(candidates.iter().enumerate().map(|(index, item)| {
            palette_row(
                index == palette.selected,
                registry,
                item,
                name_width,
                max_width,
                theme,
            )
        }));
    }
    lines.push(palette_footer(max_width, theme));
    lines
}

/// Visually separates the command chooser from the durable transcript without
/// enclosing it in a box; the composer remains directly below the palette.
fn palette_top_rule(width: u16, theme: &Theme) -> RenderLine {
    RenderLine {
        region: Region::Palette,
        spans: vec![styled(&"─".repeat(usize::from(width.max(1))), theme.muted)],
        cement_id: None,
        attributes: Attributes::default(),
    }
}

fn palette_footer(width: usize, theme: &Theme) -> RenderLine {
    palette_footer_text(
        width,
        theme,
        "↑↓ move  →/Enter open  ← back  Tab complete  Esc close",
    )
}

fn palette_footer_text(width: usize, theme: &Theme, value: &str) -> RenderLine {
    let text = truncate_plain(value, width);
    RenderLine {
        region: Region::Palette,
        spans: vec![styled(&text, theme.muted)],
        cement_id: None,
        attributes: Attributes::default(),
    }
}

fn palette_row(
    selected: bool,
    registry: &CommandRegistry,
    item: &CompletionItem,
    name_width: usize,
    width: usize,
    theme: &Theme,
) -> RenderLine {
    let marker = if selected { "▸ " } else { "  " };
    let name = format!("{}{:<name_width$}", marker, item_name(registry, item));
    let name_segment = format!("{name}  ");
    let name_seg_width = UnicodeWidthStr::width(name_segment.as_str());
    let plain = format!("{name_segment}{}", item_summary(registry, item));
    let truncated = truncate_plain(&plain, width);
    let spans = if UnicodeWidthStr::width(truncated.as_str()) <= name_seg_width {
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

pub struct PaletteBehavior;

impl Behavior for PaletteBehavior {
    type State = Screen;
    type Env = CommandRegistry;
    type Effect = UiEffect;

    fn handle(&self, key: Key, screen: &mut Screen, registry: &CommandRegistry) -> Vec<UiEffect> {
        match key {
            Key::Up => screen.palette_up_with_registry(registry),
            Key::Down => screen.palette_down_with_registry(registry),
            Key::ShiftUp if screen.statusline_editor() => screen.statusline_reorder(-1),
            Key::ShiftDown if screen.statusline_editor() => screen.statusline_reorder(1),
            Key::Esc if screen.statusline_editor() => screen.statusline_cancel(),
            Key::Esc => screen.palette_dismiss(),
            Key::Char(' ') if screen.statusline_editor() => screen.statusline_toggle(),
            Key::Enter if screen.statusline_editor() => {
                screen.statusline_commit();
                return vec![UiEffect::PersistPreferences];
            }
            Key::Left => {
                screen.palette_left_with_registry(registry);
            }
            Key::Right => {
                screen.palette_enter_with_registry(registry);
            }
            Key::Tab => complete(screen, registry),
            _ => {}
        }
        Vec::new()
    }
}

fn complete(screen: &mut Screen, registry: &CommandRegistry) {
    match screen.palette_selected_item(registry) {
        Some(CompletionItem::Command(command)) => {
            let descriptor = registry
                .command(&command)
                .expect("completion command exists");
            screen.set_input_with_registry(format!("{} ", descriptor.path().display()), registry);
            screen.palette_dismiss();
        }
        Some(CompletionItem::ArgumentValue { command, value }) => {
            let descriptor = registry
                .command(&command)
                .expect("completion command exists");
            screen.set_input_with_registry(
                format!("{} {}", descriptor.path().display(), value),
                registry,
            );
            screen.palette_dismiss();
        }
        Some(CompletionItem::Group(_)) | None => {}
    }
}

fn item_name(registry: &CommandRegistry, item: &CompletionItem) -> String {
    match item {
        CompletionItem::Group(id) => registry
            .group(id)
            .and_then(|group| group.path().last_segment())
            .map(ToString::to_string)
            .unwrap_or_default(),
        CompletionItem::Command(id) => registry
            .command(id)
            .and_then(|command| command.path().last_segment())
            .map(ToString::to_string)
            .unwrap_or_default(),
        CompletionItem::ArgumentValue { value, .. } => value.to_string(),
    }
}

fn item_summary(registry: &CommandRegistry, item: &CompletionItem) -> String {
    match item {
        CompletionItem::Group(id) => registry
            .group(id)
            .map(|group| group.summary().to_string())
            .unwrap_or_default(),
        CompletionItem::Command(id) => registry
            .command(id)
            .map(|command| command.summary().to_string())
            .unwrap_or_default(),
        CompletionItem::ArgumentValue { command, value } => registry
            .command(command)
            .and_then(|descriptor| match descriptor.schema() {
                ArgumentSchema::Enum(schema) => schema
                    .values()
                    .iter()
                    .find(|entry| entry.canonical() == value.as_ref())
                    .map(|entry| entry.display().to_string()),
                _ => None,
            })
            .unwrap_or_default(),
    }
}
