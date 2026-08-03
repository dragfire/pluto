//! Input region: the prompt line(s) plus the keystroke behavior that edits
//! `Screen::input` and submits the command. Enter handling is the local
//! reducer: it either submits the typed text to the controller or applies a
//! resolved slash command as a pure state transition and returns the resulting
//! effects.

use unicode_width::UnicodeWidthStr;

use crate::theme::Theme;
use crate::ui::command::{self, CommandResolution};
use crate::ui::components::text::{styled, wrap_text};
use crate::ui::components::{Behavior, View, ViewContext};
use crate::ui::contract::{Key, UiEffect};
use crate::ui::model::{CommandEffect, Screen, UiLayout};
use crate::ui::render::Span;
use crate::ui::view::Region;

/// Renders the prompt input. Transcript layout: inside a rounded-corner border
/// box (`╭─╮│╰─╯`). Zen: bare `› {input}` lines with no chrome. Emits the
/// prompt-prefix display width into the context so the caret column can be
/// derived structurally.
pub struct InputView;

impl View for InputView {
    fn render(&self, ctx: &mut ViewContext) {
        let layout = ctx.screen.layout;
        let (input_lines, prefix_width) =
            render_input_box(&ctx.screen.input, ctx.width, ctx.theme, layout);
        let input_len = input_lines.len();
        for (index, span) in input_lines.into_iter().enumerate() {
            // In the boxed layout the top/bottom borders are chrome and
            // everything between is content; in zen there is no chrome at all —
            // every line is content (the caret belongs to the last one either
            // way).
            let boxed = layout.shows_input_chrome();
            let region = if boxed && (index == 0 || index == input_len - 1) {
                Region::InputChrome
            } else {
                Region::InputContent
            };
            ctx.push(region, vec![span], None);
        }
        ctx.input_prefix_width = prefix_width;
    }
}

fn render_input_box(
    input: &str,
    width: u16,
    theme: &Theme,
    layout: UiLayout,
) -> (Vec<Span>, usize) {
    let prompt = format!("› {input}");
    if !layout.shows_input_chrome() {
        let prefix_width = UnicodeWidthStr::width("› ");
        let lines = wrap_text(&prompt, width)
            .into_iter()
            .map(|line| styled(&line, theme.user))
            .collect();
        return (lines, prefix_width);
    }

    let width = width.max(4) as usize;
    let inner = width.saturating_sub(4); // room for "│ " + " │"
    let content = wrap_text(&prompt, inner as u16);
    let rule = "─".repeat(inner + 2);

    let mut lines = Vec::new();
    lines.push(styled(&format!("╭{rule}╮"), theme.user));
    for line in content {
        let pad = inner.saturating_sub(UnicodeWidthStr::width(line.as_str()));
        lines.push(styled(
            &format!("│ {line}{} │", " ".repeat(pad)),
            theme.user,
        ));
    }
    lines.push(styled(&format!("╰{rule}╯"), theme.user));
    // Prefix width = "│ " + "› " before the typed text.
    let prefix_width = UnicodeWidthStr::width("│ › ");
    (lines, prefix_width)
}

/// Edits `Screen::input` on character/backspace and performs the local Enter
/// reducer.
pub struct InputBehavior;

impl Behavior for InputBehavior {
    fn handle(&mut self, key: Key, screen: &mut Screen) -> Vec<UiEffect> {
        match key {
            Key::Char(character) => {
                screen.push_char(character);
                Vec::new()
            }
            Key::Backspace => {
                screen.pop_char();
                Vec::new()
            }
            Key::Enter => reduce_enter(screen),
            _ => Vec::new(),
        }
    }
}

/// The Enter reducer for the input region: resolves the typed command and
/// either hands the submitted text to the controller or applies a command
/// effect as a pure transition, returning the effects to perform.
fn reduce_enter(screen: &mut Screen) -> Vec<UiEffect> {
    match command::resolve_enter(screen) {
        CommandResolution::OpenGroup => {
            screen.palette_enter();
            Vec::new()
        }
        CommandResolution::Prompt => match screen.submit_input() {
            Some(input) => vec![UiEffect::SubmitPrompt(input)],
            None => Vec::new(),
        },
        CommandResolution::Effect(effect) => {
            screen.clear_input_and_dismiss();
            match effect {
                CommandEffect::SetLayout(layout) => {
                    let changed = screen.apply_effect(&effect);
                    if changed {
                        vec![UiEffect::SetLayout(layout), UiEffect::PersistPreferences]
                    } else {
                        Vec::new()
                    }
                }
                CommandEffect::SetTheme(name) => vec![
                    UiEffect::SetTheme {
                        slug: name.to_string(),
                    },
                    UiEffect::PersistPreferences,
                ],
                CommandEffect::Expand(None) => {
                    screen.expand_latest_tool();
                    Vec::new()
                }
                CommandEffect::Expand(Some(n)) => {
                    screen.expand_tool(n);
                    Vec::new()
                }
                CommandEffect::Quit => vec![UiEffect::Quit],
            }
        }
    }
}
