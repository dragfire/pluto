//! Hierarchical slash-command palette.

use unicode_width::UnicodeWidthStr;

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
use pluto_tui::render::{Attributes, Region, RenderLine, Span};
use pluto_tui::text::{split_at_width, styled, styled_bold, truncate_plain};
use pluto_tui::theme::Theme;

#[derive(Debug)]
pub struct PaletteView;

impl RegionView for PaletteView {
    fn render(&self, ctx: &mut ViewContext) {
        let unified = ctx.env.screen.experiments().unified_pickers()
            && ctx
                .env
                .screen
                .palette()
                .is_some_and(|palette| !palette.dismissed && !palette.statusline_editor);
        if unified {
            // Palette choices are a live control surface, not continuation
            // text. Keep the same cement boundary as the legacy branch while
            // letting the shared picker draw both of its own rules.
            if matches!(ctx.lines.last(), Some(line) if line.region == Region::Cement) {
                ctx.push_plain(Region::Palette, "", None);
            }
            render_unified_palette(ctx);
            return;
        }

        let rows = render_palette(ctx.env.screen, ctx.env.registry, ctx.width, ctx.theme);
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

fn render_unified_palette(ctx: &mut ViewContext) {
    let screen = ctx.env.screen;
    let registry = ctx.env.registry;
    let Some(palette) = screen.palette() else {
        return;
    };
    let width = ctx.width as usize;
    let query = screen.input_chars().strip_prefix('/').unwrap_or_default();
    render_unified_header(
        ctx,
        "Command palette ",
        query,
        PickerLegend::new("→/Enter open").after_enter("← back • Tab complete"),
    );

    if let Some(error) = screen.command_error() {
        ctx.push_line(palette_message(
            &format!("  error: {error}"),
            width,
            ctx.theme.error,
        ));
    }

    let candidates = screen.palette_candidates_with_registry(registry);
    if candidates.is_empty() {
        ctx.push_line(palette_message(
            "  no matching command",
            width,
            ctx.theme.muted,
        ));
        if screen.experiments().palette_groups()
            && palette.path.is_root()
            && palette.argument_command.is_none()
        {
            ctx.push_line(palette_message(
                &format!("  ↵ sends {:?} to the model as text", screen.input_chars()),
                width,
                ctx.theme.muted,
            ));
            let near_misses = registry
                .palette_near_misses(&palette.path, screen.palette_prefix(), 3)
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
    let prefix = screen.palette_prefix();
    if screen.experiments().palette_groups() && palette.argument_command.is_none() {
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
                    availability: screen.palette_item_availability(registry, item),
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
                availability: screen.palette_item_availability(registry, item),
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
        return lines;
    }
    if screen.experiments().palette_groups() && palette.argument_command.is_none() {
        return render_grouped_palette(screen, registry, &palette, max_width, theme);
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

fn render_grouped_palette(
    screen: &Screen,
    registry: &CommandRegistry,
    palette: &crate::ui::screen::PaletteState,
    width: usize,
    theme: &Theme,
) -> Vec<RenderLine> {
    let candidates = screen.palette_candidates_with_registry(registry);
    let mut lines = Vec::new();
    if let Some(error) = screen.command_error() {
        lines.push(palette_message(
            &format!("  error: {error}"),
            width,
            theme.error,
        ));
    }
    if candidates.is_empty() {
        return render_grouped_no_match(screen, registry, palette, width, theme, lines);
    }

    let name_width = candidates
        .iter()
        .map(|item| UnicodeWidthStr::width(item_name(registry, item).as_str()))
        .max()
        .unwrap_or(0);
    let prefix = screen.palette_prefix();
    // Candidate indices belong to the reducer's ranked list. Rows are emitted
    // in the fixed section order separately, so inserting headers never shifts
    // the index that Enter dispatches. The comparison uses the original
    // candidate index rather than the row's position for exactly that reason.
    for group in PaletteGroup::ALL {
        let mut group_rows = candidates
            .iter()
            .enumerate()
            .filter(|(_, item)| section_group(registry, item) == group)
            .peekable();
        if group_rows.peek().is_none() {
            continue;
        }
        lines.push(palette_section_header(group, width, theme));
        for (index, item) in group_rows {
            let matches = registry
                .palette_match_indices(item, prefix)
                .unwrap_or_default();
            let availability = screen.palette_item_availability(registry, item);
            lines.push(grouped_palette_row(GroupedPaletteRow {
                selected: index == palette.selected,
                selection_marker: "▸",
                registry,
                item,
                matched_indices: &matches,
                name_width,
                width,
                theme,
                availability,
            }));
        }
    }
    lines.push(palette_footer(width, theme));
    lines
}

fn render_grouped_no_match(
    screen: &Screen,
    registry: &CommandRegistry,
    palette: &crate::ui::screen::PaletteState,
    width: usize,
    theme: &Theme,
    mut lines: Vec<RenderLine>,
) -> Vec<RenderLine> {
    lines.push(palette_message("  no matching command", width, theme.muted));
    if palette.path.is_root() && palette.argument_command.is_none() {
        lines.push(palette_message(
            &format!("  ↵ sends {:?} to the model as text", screen.input_chars()),
            width,
            theme.muted,
        ));
        let near_misses = registry
            .palette_near_misses(&palette.path, screen.palette_prefix(), 3)
            .into_iter()
            .map(|item| item_name(registry, &item))
            .collect::<Vec<_>>();
        if !near_misses.is_empty() {
            lines.push(palette_message(
                &format!("  near misses: {}", near_misses.join(" · ")),
                width,
                theme.muted,
            ));
        }
    }
    lines.push(palette_footer(width, theme));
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
        vec![styled(&truncated, theme.foreground)]
    } else {
        let (name_part, summary_part) = split_at_width(&truncated, name_seg_width);
        let mut spans = vec![styled(&name_part, theme.foreground)];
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

#[derive(Debug)]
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
