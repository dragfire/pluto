//! Prompt input rendering and behavior.

use unicode_width::UnicodeWidthStr;

use crate::ui::command::CommandRegistry;
use crate::ui::command::availability::AvailabilityFacts;
use crate::ui::command::dispatch::submit;
use crate::ui::components::{Behavior, RegionView, ViewContext};
use crate::ui::contract::{Key, UiEffect};
use crate::ui::screen::Screen;
use crate::ui::screen::statusline::UiLayout;
use pluto_tui::render::{Region, Span};
use pluto_tui::text::{styled, styled_bold, truncate_plain, wrap_text};
use pluto_tui::theme::Theme;

#[derive(Debug)]
pub struct InputView;

impl RegionView for InputView {
    fn render(&self, ctx: &mut ViewContext) {
        render_pending_steers(ctx);
        let layout = ctx.env.screen.statusline_state().layout();
        let (input_lines, caret_column) = render_input_box(
            ctx.env.screen.composer().text(),
            ctx.width,
            ctx.theme,
            layout,
        );
        let input_len = input_lines.len();
        for (index, row) in input_lines.into_iter().enumerate() {
            let boxed = layout.shows_input_chrome();
            let region = if boxed && (index == 0 || index == input_len - 1) {
                Region::InputChrome
            } else {
                Region::InputContent
            };
            ctx.push(region, row, None);
        }
        ctx.caret_column = Some(pluto_tui::geometry::capped_u16(caret_column));
    }
}

fn render_pending_steers(ctx: &mut ViewContext) {
    let pending = ctx
        .env
        .screen
        .composer()
        .steers()
        .cloned()
        .collect::<Vec<_>>();
    for steer in &pending {
        let wrapped = wrap_text(
            &format!("{} {}", crate::ui::PROMPT_MARKER, steer.text),
            ctx.width,
        );
        let clipped = wrapped.len() > 3;
        for (index, row) in wrapped.into_iter().take(3).enumerate() {
            let row = if clipped && index == 2 {
                truncate_plain(&format!("{row}…"), ctx.width as usize)
            } else {
                row
            };
            ctx.push(
                Region::InputContent,
                prompt_row(&row, index == 0, ctx.theme),
                None,
            );
        }
    }
    if !pending.is_empty() {
        let label = if pending.len() == 1 {
            "Pending steer · applies before the next model request".to_string()
        } else {
            format!(
                "{} pending steers · apply before the next model request",
                pending.len()
            )
        };
        for row in wrap_text(&label, ctx.width) {
            ctx.push(
                Region::InputContent,
                vec![styled(&row, ctx.theme.muted)],
                None,
            );
        }
    }
    if let Some(notice) = ctx.env.screen.composer().steer_notice() {
        for row in wrap_text(notice, ctx.width) {
            ctx.push(
                Region::InputContent,
                vec![styled(&row, ctx.theme.muted)],
                None,
            );
        }
    }
}

/// Lay out the composer: its rows, and the column the caret sits at on the last
/// of them.
///
/// The box is chrome and takes `theme.muted`; only what the user typed carries
/// `theme.prompt` — the same ink it keeps once cemented, so the text does not
/// change color at the moment it is submitted. Border and content are separate spans on the same row, which
/// is what lets the two colors coexist without splitting the row into
/// separately-positioned pieces.
///
/// The caret column is returned from here, and only from here, because the wrap
/// is what decides it. A composer holding one short line puts the caret at
/// `border + "❯ " + input`; one holding a wrapped or pasted multi-row prompt
/// puts it after the *last* row, which has no `❯ ` of its own and bears no
/// relation to the total width of the input.
/// One row of prompt text, with the marker carrying the weight.
///
/// Only the first row has a marker; the rest is what was typed. Splitting here
/// rather than at each caller keeps the composer, a queued steer and the zen
/// composer from disagreeing about which run is bold.
fn prompt_row(line: &str, first: bool, theme: &Theme) -> Vec<Span> {
    if first && let Some(rest) = line.strip_prefix(crate::ui::PROMPT_MARKER) {
        return vec![
            styled_bold(crate::ui::PROMPT_MARKER, theme.prompt),
            styled(rest, theme.prompt),
        ];
    }
    vec![styled(line, theme.prompt)]
}

fn render_input_box(
    input: &str,
    width: u16,
    theme: &Theme,
    layout: UiLayout,
) -> (Vec<Vec<Span>>, usize) {
    let prompt = format!("{} {input}", crate::ui::PROMPT_MARKER);
    if !layout.shows_input_chrome() {
        let content = wrap_text(&prompt, width);
        let caret_column = last_row_width(&content);
        return (
            content
                .iter()
                .enumerate()
                .map(|(index, line)| prompt_row(line, index == 0, theme))
                .collect(),
            caret_column,
        );
    }
    let width = width.max(4) as usize;
    let inner = width.saturating_sub(4);
    let content = wrap_text(&prompt, pluto_tui::geometry::capped_u16(inner));
    let border_width = UnicodeWidthStr::width("│ ");
    let caret_column = border_width + last_row_width(&content);
    let rule = "─".repeat(inner + 2);
    let mut lines = vec![vec![styled(&format!("╭{rule}╮"), theme.muted)]];
    for (index, line) in content.iter().enumerate() {
        let pad = inner.saturating_sub(UnicodeWidthStr::width(line.as_str()));
        let mut row = vec![styled("│ ", theme.muted)];
        row.extend(prompt_row(line, index == 0, theme));
        row.push(styled(&format!("{} │", " ".repeat(pad)), theme.muted));
        lines.push(row);
    }
    lines.push(vec![styled(&format!("╰{rule}╯"), theme.muted)]);
    (lines, caret_column)
}

/// Display width of the last composer row — where the next character lands.
///
/// `wrap_text` always yields at least one row (an empty input wraps to `❯ `),
/// so the zero here is defensive rather than reachable.
fn last_row_width(content: &[String]) -> usize {
    content
        .last()
        .map_or(0, |line| UnicodeWidthStr::width(line.as_str()))
}

#[derive(Debug)]
pub struct InputBehavior;

impl Behavior for InputBehavior {
    type State = Screen;
    type Env = CommandRegistry;
    type Effect = UiEffect;

    fn handle(&self, key: Key, screen: &mut Screen, registry: &CommandRegistry) -> Vec<UiEffect> {
        match key {
            Key::Char(character) => {
                let facts =
                    AvailabilityFacts::new(screen.turn().is_busy(), screen.turn().is_cancelling());
                screen
                    .composer_mut()
                    .push_char_with_registry(character, registry, facts);
                Vec::new()
            }
            Key::Backspace => {
                let facts =
                    AvailabilityFacts::new(screen.turn().is_busy(), screen.turn().is_cancelling());
                screen
                    .composer_mut()
                    .pop_char_with_registry(registry, facts);
                Vec::new()
            }
            Key::Enter => submit(screen, registry),
            // Recall submitted prompts. Guarded by `palette_visible` so Up/Down
            // keep steering the open palette: `InputBehavior` runs before
            // `PaletteBehavior` in `reduce_key`, so without the guard a palette
            // navigation key would also rewrite the composer. Overlays,
            // approvals, and the statusline editor never reach here — the key
            // router handles them earlier.
            Key::Up if !screen.composer().palette_visible() => {
                if let Some(entry) = screen.composer_mut().history_up() {
                    let facts = AvailabilityFacts::new(
                        screen.turn().is_busy(),
                        screen.turn().is_cancelling(),
                    );
                    screen
                        .composer_mut()
                        .set_input_with_registry(entry, registry, facts);
                }
                Vec::new()
            }
            Key::Down if !screen.composer().palette_visible() => {
                if let Some(entry) = screen.composer_mut().history_down() {
                    let facts = AvailabilityFacts::new(
                        screen.turn().is_busy(),
                        screen.turn().is_cancelling(),
                    );
                    screen
                        .composer_mut()
                        .set_input_with_registry(entry, registry, facts);
                }
                Vec::new()
            }
            Key::Esc
            | Key::Tab
            | Key::BackTab
            | Key::Up
            | Key::Down
            | Key::ShiftUp
            | Key::ShiftDown
            | Key::Left
            | Key::Right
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
            | Key::ShiftRight => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::ui::command::availability::AvailabilityFacts;
    use crate::ui::command::{
        ArgumentSchema, CommandDescriptor, CommandId, CommandOrigin, CommandParseError,
        CommandPath, CommandRegistryBuilder, GroupDescriptor, GroupId, parse, test_registry,
    };
    use crate::ui::contract::{Key, PlutoEvent, Reducer, UiEffect, UiEvent};
    use crate::ui::screen::Screen;
    use crate::ui::state::UiState;
    use crate::ui::view::layout_with_registry;
    use pluto_tui::render::Region;
    use pluto_tui::theme::Theme;
    use std::sync::Arc;

    #[test]
    fn selected_no_argument_commands_precede_raw_parse() {
        let registry = test_registry();
        let mut state = UiState::new(Arc::clone(&registry));
        for key in [Key::Char('/'), Key::Char('q'), Key::Enter] {
            let effects = state.reduce(UiEvent::Key(key));
            if key == Key::Enter {
                assert_eq!(effects, vec![UiEffect::Quit]);
            }
        }
        assert!(state.screen().composer().text().is_empty());

        let mut state = UiState::new(registry);
        for key in [Key::Char('/'), Key::Char('e'), Key::Char('x'), Key::Enter] {
            let effects = state.reduce(UiEvent::Key(key));
            assert!(!effects.contains(&UiEffect::SubmitPrompt(String::new())));
        }
        assert!(state.screen().composer().text().is_empty());
    }

    /// The full reducer key path, not just `Screen` methods: typed characters,
    /// Enter (which records through `submit_input`, then `submit_steer` once the
    /// model is busy), and Up/Down recall with draft restoration.
    #[test]
    fn up_and_down_recall_submitted_prompts_through_the_reducer() {
        let registry = test_registry();
        let mut state = UiState::new(registry);
        for text in ["a", "b"] {
            for character in text.chars() {
                state.reduce(UiEvent::Key(Key::Char(character)));
            }
            state.reduce(UiEvent::Key(Key::Enter));
        }
        for character in "wip".chars() {
            state.reduce(UiEvent::Key(Key::Char(character)));
        }

        state.reduce(UiEvent::Key(Key::Up));
        assert_eq!(state.screen().composer().text(), "b");
        state.reduce(UiEvent::Key(Key::Up));
        assert_eq!(state.screen().composer().text(), "a");
        state.reduce(UiEvent::Key(Key::Down));
        assert_eq!(state.screen().composer().text(), "b");
        // Past the newest entry the draft typed before browsing returns.
        state.reduce(UiEvent::Key(Key::Down));
        assert_eq!(state.screen().composer().text(), "wip");
    }

    /// Regression: `InputBehavior` runs before `PaletteBehavior` in
    /// `reduce_key`, so Up/Down with the palette open must stay palette
    /// navigation rather than rewriting the composer with recalled history.
    /// The `palette_visible` guard on the new arms is what keeps the existing
    /// `palette_selection_wraps_at_both_ends` test passing.
    #[test]
    fn palette_navigation_wins_over_history_recall_while_open() {
        let registry = test_registry();
        let mut state = UiState::new(registry);
        // Record one real prompt for recall.
        for character in "how do i parse".chars() {
            state.reduce(UiEvent::Key(Key::Char(character)));
        }
        state.reduce(UiEvent::Key(Key::Enter));
        // Open the palette on top of the busy composer.
        for key in [Key::Char('/'), Key::Char('t')] {
            state.reduce(UiEvent::Key(key));
        }
        assert!(
            state
                .screen()
                .composer()
                .palette()
                .is_some_and(|palette| !palette.dismissed)
        );

        state.reduce(UiEvent::Key(Key::Up));
        assert!(
            state
                .screen()
                .composer()
                .palette()
                .is_some_and(|palette| !palette.dismissed),
            "palette navigation must keep the palette open"
        );
        state.reduce(UiEvent::Key(Key::Down));
        assert_eq!(
            state.screen().composer().text(),
            "/t",
            "palette Up/Down must not rewrite the composer with recalled history"
        );

        // Once dismissed, Up is history recall again.
        state.reduce(UiEvent::Key(Key::Esc));
        state.reduce(UiEvent::Key(Key::Up));
        assert_eq!(state.screen().composer().text(), "how do i parse");
    }

    #[test]
    fn executing_a_command_ends_history_browsing() {
        let registry = test_registry();
        let mut state = UiState::new(registry);
        for text in ["a", "b"] {
            for character in text.chars() {
                state.reduce(UiEvent::Key(Key::Char(character)));
            }
            state.reduce(UiEvent::Key(Key::Enter));
        }
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            pluto_engine::agent::AgentEvent::PromptTurnComplete {
                response: String::new(),
            },
        )));

        state.reduce(UiEvent::Key(Key::Up));
        assert_eq!(state.screen().composer().text(), "b");

        // Use the command entry path, including its input clearing, rather
        // than invoking the Screen reset directly. The next Up must start at
        // the newest entry instead of continuing from the stale cursor.
        state.reduce(UiEvent::Key(Key::Backspace));
        for character in "/clear".chars() {
            state.reduce(UiEvent::Key(Key::Char(character)));
        }
        state.reduce(UiEvent::Key(Key::Enter));
        assert!(state.screen().composer().text().is_empty());

        state.reduce(UiEvent::Key(Key::Up));
        assert_eq!(state.screen().composer().text(), "b");
    }

    #[test]
    fn enum_tab_completion_dismisses_and_selected_value_enters() {
        let registry = test_registry();
        let mut state = UiState::new(registry);
        for key in [Key::Char('/'), Key::Char('t'), Key::Char('h'), Key::Tab] {
            state.reduce(UiEvent::Key(key));
        }
        assert_eq!(state.screen().composer().text(), "/theme ");
        assert!(
            state
                .screen()
                .composer()
                .palette()
                .is_some_and(|palette| palette.dismissed)
        );
    }

    #[test]
    fn command_errors_are_preserved_dismissed_and_cleared_by_editing() {
        let registry = test_registry();
        let mut state = UiState::new(registry);
        // An unmatched slash query is sent to the model, so it is no longer a
        // command error. A *matched* command with a bad argument still is.
        for character in "/theme nosuchtheme".chars() {
            state.reduce(UiEvent::Key(Key::Char(character)));
        }
        state.reduce(UiEvent::Key(Key::Enter));
        assert_eq!(state.screen().composer().text(), "/theme nosuchtheme");
        assert!(state.screen().composer().command_error().is_some());
        state.reduce(UiEvent::Key(Key::Esc));
        assert!(
            state
                .screen()
                .composer()
                .palette()
                .is_some_and(|palette| palette.dismissed)
        );
        state.reduce(UiEvent::Key(Key::Char('w')));
        assert!(state.screen().composer().command_error().is_none());
        assert!(
            state
                .screen()
                .composer()
                .palette()
                .is_some_and(|palette| !palette.dismissed)
        );
    }

    #[test]
    fn command_error_renders_above_palette_footer() {
        let registry = test_registry();
        let mut screen = Screen::new();
        let facts = AvailabilityFacts::new(screen.turn().is_busy(), screen.turn().is_cancelling());
        screen
            .composer_mut()
            .set_input_with_registry("/unknown", &registry, facts);
        screen
            .composer_mut()
            .set_command_error(CommandParseError::UnknownCommand("unknown".into()));
        let frame = layout_with_registry(&screen, 80, 24, &Theme::dark(), &registry);
        let error = frame
            .lines
            .iter()
            .position(|line| {
                line.region == Region::Palette && line.plain_text().starts_with("  error:")
            })
            .expect("the palette renders its command error");
        // The palette footer is structurally the final `Region::Palette` row.
        // Its wording belongs to the picker experiment and must not be the
        // test's anchor; this still verifies the error stays above the footer
        // on either rendering branch.
        let footer = frame
            .lines
            .iter()
            .rposition(|line| line.region == Region::Palette)
            .expect("an open palette has a final palette row");
        assert!(error < footer);
    }

    #[test]
    fn nested_paths_round_trip_through_palette_and_parser() {
        let root_group = GroupDescriptor::new(
            GroupId::new("pluto.test.plugin").unwrap(),
            CommandPath::new(["plugin"]).unwrap(),
            "plugin commands",
            CommandOrigin::BuiltIn,
        )
        .unwrap();
        let group = GroupDescriptor::new(
            GroupId::new("pluto.test.git").unwrap(),
            CommandPath::new(["plugin", "git"]).unwrap(),
            "git commands",
            CommandOrigin::BuiltIn,
        )
        .unwrap();
        let command = CommandDescriptor::new(
            CommandId::new("pluto.test.commit").unwrap(),
            CommandPath::new(["plugin", "git", "commit"]).unwrap(),
            "commit changes",
            ArgumentSchema::None,
            CommandOrigin::BuiltIn,
        )
        .unwrap();
        let registry = CommandRegistryBuilder::new()
            .group(root_group)
            .group(group)
            .command(command)
            .build()
            .unwrap();
        let mut screen = Screen::new();
        let facts = AvailabilityFacts::new(false, false);
        screen
            .composer_mut()
            .push_char_with_registry('/', &registry, facts);
        assert!(screen.palette_enter_with_registry(&registry));
        assert!(screen.palette_enter_with_registry(&registry));
        assert_eq!(screen.composer().text(), "/plugin git ");
        assert_eq!(screen.composer().palette_candidates(&registry).len(), 1);
        assert!(screen.composer().text().split_whitespace().count() < 3);
        let parsed = parse(&registry, "/plugin git commit").unwrap();
        assert_eq!(parsed.command().as_str(), "pluto.test.commit");
    }
}
