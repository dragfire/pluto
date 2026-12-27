//! Hierarchical slash-command palette.

use unicode_width::UnicodeWidthStr;

use crate::ui::command::availability::AvailabilityFacts;
use crate::ui::command::{
    ArgumentSchema, CommandAvailability, CommandRegistry, CompletionItem, PaletteAffordance,
    PaletteGroup, PaletteRisk,
};
use crate::ui::components::picker::{
    PickerLegend, SELECTED_MARKER, availability_marker, availability_reason, render_unified_footer,
    render_unified_header,
};
use crate::ui::components::{Behavior, RegionView, ViewContext};
use crate::ui::contract::{Key, UiEffect};
use crate::ui::screen::Screen;
use crate::ui::screen::statusline::StatusLine;
use pluto_tui::render::{Attributes, Region, RenderLine, Span};
use pluto_tui::text::{split_at_width, styled, styled_bold, truncate_plain};
use pluto_tui::theme::Theme;

#[derive(Debug)]
pub struct PaletteView;

impl RegionView for PaletteView {
    fn render(&self, ctx: &mut ViewContext) {
        let cement_before_palette =
            matches!(ctx.lines.last(), Some(line) if line.region == Region::Cement);
        Self::render_with_cement_boundary(ctx, cement_before_palette);
    }
}

impl PaletteView {
    pub(crate) fn render_with_cement_boundary(ctx: &mut ViewContext, cement_before_palette: bool) {
        // The status-line editor keeps its own rendering; see
        // `render_statusline_editor`.
        let unified = ctx
            .env
            .screen
            .composer()
            .palette()
            .is_some_and(|palette| !palette.dismissed && !palette.statusline_editor);
        if unified {
            // Palette choices are a live control surface, not continuation
            // text. Keep the same cement boundary as the legacy branch while
            // letting the shared picker draw both of its own rules.
            if cement_before_palette {
                ctx.push_plain(Region::Palette, "", None);
            }
            render_unified_palette(ctx);
            return;
        }

        let rows = render_statusline_editor(ctx.env.screen, ctx.width, ctx.theme);
        if rows.is_empty() {
            return;
        }
        // Palette choices are a live control surface, not continuation text.
        // Give them one row of air after durable transcript content, while the
        // composer itself remains attached to the palette footer.
        if cement_before_palette {
            ctx.push_plain(Region::Palette, "", None);
        }
        ctx.push_line(palette_top_rule(ctx.width, ctx.theme));
        for row in rows {
            ctx.push_line(row);
        }
    }
}

fn render_unified_palette(ctx: &mut ViewContext) {
    let screen = ctx.env.screen;
    let registry = ctx.env.registry;
    let Some(palette) = screen.composer().palette() else {
        return;
    };
    let width = ctx.width as usize;
    let query = screen
        .composer()
        .text()
        .strip_prefix('/')
        .unwrap_or_default();
    render_unified_header(
        ctx,
        "Command palette ",
        query,
        PickerLegend::new("→/Enter open").after_enter("← back • Tab complete"),
    );

    if let Some(error) = screen.composer().command_error() {
        ctx.push_line(palette_message(
            &format!("  error: {error}"),
            width,
            ctx.theme.error,
        ));
    }

    let candidates = screen.composer().palette_candidates(registry);
    if candidates.is_empty() {
        ctx.push_line(palette_message(
            "  no matching command",
            width,
            ctx.theme.muted,
        ));
        if palette.path.is_root() && palette.argument_command.is_none() {
            ctx.push_line(palette_message(
                &format!(
                    "  ↵ sends {:?} to the model as text",
                    screen.composer().text()
                ),
                width,
                ctx.theme.muted,
            ));
            let near_misses = registry
                .palette_near_misses(&palette.path, screen.composer().palette_prefix(), 3)
                .into_iter()
                .map(|item| item_name(registry, &item))
                .collect::<Vec<_>>();
            if !near_misses.is_empty() {
                ctx.push_line(palette_message(
                    &format!("  near misses: {}", near_misses.join(" · ")),
                    width,
                    ctx.theme.muted,
                ));
            }
        }
        render_unified_footer(ctx);
        return;
    }

    let name_width = candidates
        .iter()
        .map(|item| UnicodeWidthStr::width(item_name(registry, item).as_str()))
        .max()
        .unwrap_or(0);
    let prefix = screen.composer().palette_prefix();
    let facts = AvailabilityFacts::new(screen.turn().is_busy(), screen.turn().is_cancelling());
    if palette.argument_command.is_none() {
        // Candidate indices belong to the reducer's ranked list. The group
        // headings below are renderer-only, so inserting them cannot change
        // the index Enter dispatches.
        for group in PaletteGroup::ALL {
            let mut group_rows = candidates
                .iter()
                .enumerate()
                .filter(|(_, item)| section_group(registry, item) == group)
                .peekable();
            if group_rows.peek().is_none() {
                continue;
            }
            ctx.push_line(palette_section_header(group, width, ctx.theme));
            for (index, item) in group_rows {
                let matches = registry
                    .palette_match_indices(item, prefix)
                    .unwrap_or_default();
                ctx.push_line(grouped_palette_row(GroupedPaletteRow {
                    selected: index == palette.selected,
                    selection_marker: SELECTED_MARKER,
                    registry,
                    item,
                    matched_indices: &matches,
                    name_width,
                    width,
                    theme: ctx.theme,
                    availability: screen
                        .composer()
                        .palette_item_availability(registry, item, facts),
                }));
            }
        }
    } else {
        for (index, item) in candidates.iter().enumerate() {
            let matches = registry
                .palette_match_indices(item, prefix)
                .unwrap_or_default();
            ctx.push_line(grouped_palette_row(GroupedPaletteRow {
                selected: index == palette.selected,
                selection_marker: SELECTED_MARKER,
                registry,
                item,
                matched_indices: &matches,
                name_width,
                width,
                theme: ctx.theme,
                availability: screen
                    .composer()
                    .palette_item_availability(registry, item, facts),
            }));
        }
    }

    render_unified_footer(ctx);
}

/// Every candidate must land in exactly one section. A candidate the registry
/// cannot resolve still holds its index in the reducer's ranked list, so
/// dropping it here would leave Enter acting on a row nobody can see; it is
/// shown under the first section instead. Deliberately not logged: this runs
/// on every palette frame.
fn section_group(registry: &CommandRegistry, item: &CompletionItem) -> PaletteGroup {
    registry
        .palette_group(item)
        .unwrap_or(PaletteGroup::Session)
}

/// The status-line editor's own list. It keeps a private rendering because
/// it is a different input grammar — toggles and reordering, not selection
/// — and was deliberately left out of the unified picker family.
fn render_statusline_editor(screen: &Screen, width: u16, theme: &Theme) -> Vec<RenderLine> {
    let Some(palette) = screen.composer().palette() else {
        return Vec::new();
    };
    if palette.dismissed || !palette.statusline_editor {
        return Vec::new();
    }
    let max_width = width as usize;
    let mut lines = screen
        .statusline_state()
        .effective()
        .order()
        .enumerate()
        .map(|(index, status)| {
            let marker = if index == palette.selected {
                "▸"
            } else {
                " "
            };
            let check = if screen
                .statusline_state()
                .is_visible(status, screen.auto_approve())
            {
                "x"
            } else {
                " "
            };
            let label = if status == StatusLine::Subagents {
                "subagents (while occupied)"
            } else {
                status.label()
            };
            let text = truncate_plain(&format!("{marker} [{check}] {label}"), max_width);
            RenderLine {
                region: Region::Palette,
                spans: vec![styled(&text, theme.foreground)],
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
    lines
}

fn palette_message(text: &str, width: usize, color: crossterm::style::Color) -> RenderLine {
    RenderLine {
        region: Region::Palette,
        spans: vec![styled(&truncate_plain(text, width), color)],
        cement_id: None,
        attributes: Attributes::default(),
    }
}

fn palette_section_header(group: PaletteGroup, width: usize, theme: &Theme) -> RenderLine {
    let label = match group {
        PaletteGroup::Session => "SESSION",
        PaletteGroup::Configure => "CONFIGURE",
        PaletteGroup::Safety => "SAFETY",
    };
    palette_message(label, width, theme.muted)
}

struct GroupedPaletteRow<'a> {
    selected: bool,
    selection_marker: &'a str,
    registry: &'a CommandRegistry,
    item: &'a CompletionItem,
    matched_indices: &'a [usize],
    name_width: usize,
    width: usize,
    theme: &'a Theme,
    availability: CommandAvailability,
}

fn grouped_palette_row(row: GroupedPaletteRow<'_>) -> RenderLine {
    let GroupedPaletteRow {
        selected,
        selection_marker,
        registry,
        item,
        matched_indices,
        name_width,
        width,
        theme,
        availability,
    } = row;
    let marker = if selected {
        format!("{selection_marker} ")
    } else {
        "  ".to_string()
    };
    let item_name = item_name(registry, item);
    let name = format!("{}{:<name_width$}", marker, item_name);
    let name_segment = format!("{name}  ");
    let name_segment_width = UnicodeWidthStr::width(name_segment.as_str());
    let (summary, summary_color) = match availability {
        CommandAvailability::Available => (item_summary(registry, item), theme.muted),
        CommandAvailability::Deferred(reason) => {
            (availability_reason(reason).to_string(), theme.prompt)
        }
        CommandAvailability::Refused(reason) => {
            (availability_reason(reason).to_string(), theme.error)
        }
    };
    let mut decorations = String::new();
    if let Some(marker) = availability_marker(availability) {
        decorations.push_str(&format!("  {marker}"));
    }
    if !matches!(availability, CommandAvailability::Refused(_))
        && matches!(
            registry.palette_affordance(item),
            Some(PaletteAffordance::Open)
        )
    {
        decorations.push_str("  ▸");
    }
    if matches!(
        registry.palette_risk(item),
        Some(PaletteRisk::ChangesHostExecutionPolicy)
    ) {
        decorations.push_str("  ⚠");
    }
    let plain = format!("{name_segment}{summary}{decorations}");
    let truncated = truncate_plain(&plain, width);
    let spans = if UnicodeWidthStr::width(truncated.as_str()) <= name_segment_width {
        palette_name_spans(&truncated, matched_indices, &item_name, theme)
    } else {
        let (name_part, summary_part) = split_at_width(&truncated, name_segment_width);
        let mut spans = palette_name_spans(&name_part, matched_indices, &item_name, theme);
        if !summary_part.is_empty() {
            spans.push(styled(&summary_part, summary_color));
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

fn palette_name_spans(
    text: &str,
    matched_indices: &[usize],
    name: &str,
    theme: &Theme,
) -> Vec<Span> {
    let marker_chars = 2;
    let name_char_count = name.chars().count();
    let mut spans = Vec::new();
    let mut run = String::new();
    let mut run_bold = false;
    for (index, character) in text.chars().enumerate() {
        let is_name = index >= marker_chars && index < marker_chars + name_char_count;
        let name_index = index.saturating_sub(marker_chars);
        let bold = is_name && matched_indices.contains(&name_index);
        if !run.is_empty() && bold != run_bold {
            spans.push(if run_bold {
                styled_bold(&run, theme.foreground)
            } else {
                styled(&run, theme.foreground)
            });
            run.clear();
        }
        run.push(character);
        run_bold = bold;
    }
    if !run.is_empty() {
        spans.push(if run_bold {
            styled_bold(&run, theme.foreground)
        } else {
            styled(&run, theme.foreground)
        });
    }
    spans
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

fn palette_footer_text(width: usize, theme: &Theme, value: &str) -> RenderLine {
    let text = truncate_plain(value, width);
    RenderLine {
        region: Region::Palette,
        spans: vec![styled(&text, theme.muted)],
        cement_id: None,
        attributes: Attributes::default(),
    }
}

#[derive(Debug)]
pub struct PaletteBehavior;

impl Behavior for PaletteBehavior {
    type State = Screen;
    type Env = CommandRegistry;
    type Effect = UiEffect;

    fn handle(&self, key: Key, screen: &mut Screen, registry: &CommandRegistry) -> Vec<UiEffect> {
        match key {
            Key::Up => screen.composer_mut().palette_step(registry, -1),
            Key::Down => screen.composer_mut().palette_step(registry, 1),
            Key::ShiftUp if screen.composer().statusline_editor() => screen.statusline_reorder(-1),
            Key::ShiftDown if screen.composer().statusline_editor() => screen.statusline_reorder(1),
            Key::Esc if screen.composer().statusline_editor() => screen.statusline_cancel(),
            Key::Esc => screen.palette_dismiss(),
            Key::Char(' ') if screen.composer().statusline_editor() => {
                let selected = screen
                    .composer()
                    .palette()
                    .map_or(0, |palette| palette.selected);
                screen.statusline_state_mut().toggle_at(selected);
            }
            Key::Enter if screen.composer().statusline_editor() => {
                screen.statusline_commit();
                return vec![UiEffect::PersistPreferences];
            }
            Key::Left => {
                let facts =
                    AvailabilityFacts::new(screen.turn().is_busy(), screen.turn().is_cancelling());
                screen.composer_mut().palette_left(registry, facts);
            }
            Key::Right => {
                screen.palette_enter_with_registry(registry);
            }
            Key::Tab => complete(screen, registry),
            Key::Char(_)
            | Key::Backspace
            | Key::Enter
            | Key::BackTab
            | Key::ShiftUp
            | Key::ShiftDown
            | Key::Ctrl(_)
            | Key::Alt(_)
            | Key::Home
            | Key::End
            | Key::PageUp
            | Key::PageDown
            | Key::Delete
            | Key::Insert
            | Key::Function(_)
            | Key::ShiftLeft
            | Key::ShiftRight => {}
        }
        Vec::new()
    }
}

fn complete(screen: &mut Screen, registry: &CommandRegistry) {
    match screen.composer().palette_selected_item(registry) {
        Some(CompletionItem::Command(command)) => {
            // A completion item naming a command the registry does not hold is
            // a desynchronized pair, not a reason to panic in a key handler:
            // leave the typed text and the open palette exactly as they are.
            let Some(descriptor) = registry.command(&command) else {
                return;
            };
            let facts =
                AvailabilityFacts::new(screen.turn().is_busy(), screen.turn().is_cancelling());
            screen.composer_mut().set_input_with_registry(
                format!("{} ", descriptor.path().display()),
                registry,
                facts,
            );
            screen.palette_dismiss();
        }
        Some(CompletionItem::ArgumentValue { command, value }) => {
            // Same no-op as above, and the same reason.
            let Some(descriptor) = registry.command(&command) else {
                return;
            };
            let facts =
                AvailabilityFacts::new(screen.turn().is_busy(), screen.turn().is_cancelling());
            screen.composer_mut().set_input_with_registry(
                format!("{} {}", descriptor.path().display(), value),
                registry,
                facts,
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
