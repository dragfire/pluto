//! Prompt input rendering and slash-command dispatch.

use unicode_width::UnicodeWidthStr;

use crate::theme::Theme;
use crate::ui::command::{
    self, CommandId, CommandInvocation, CommandOrigin, CommandRegistry, CompletionItem,
    EXPAND_COMMAND, LAYOUT_COMMAND, MODEL_SELECT_COMMAND, ParsedArgument, QUIT_COMMAND,
    THEME_SELECT_COMMAND,
};
use crate::ui::components::text::{styled, wrap_text};
use crate::ui::components::{Behavior, View, ViewContext};
use crate::ui::contract::{Key, UiEffect};
use crate::ui::model::{Screen, UiLayout};
use crate::ui::render::Span;
use crate::ui::view::Region;

pub struct InputView;

impl View for InputView {
    fn render(&self, ctx: &mut ViewContext) {
        let layout = ctx.screen.layout;
        let (input_lines, caret_column) =
            render_input_box(&ctx.screen.input, ctx.width, ctx.theme, layout);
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
        ctx.input_caret_column = caret_column;
    }
}

/// Lay out the composer: its rows, and the column the caret sits at on the last
/// of them.
///
/// The box is chrome and takes `theme.muted`; only what the user typed carries
/// `theme.user`. Border and content are separate spans on the same row, which
/// is what lets the two colors coexist without splitting the row into
/// separately-positioned pieces.
///
/// The caret column is returned from here, and only from here, because the wrap
/// is what decides it. A composer holding one short line puts the caret at
/// `border + "› " + input`; one holding a wrapped or pasted multi-row prompt
/// puts it after the *last* row, which has no `› ` of its own and bears no
/// relation to the total width of the input.
fn render_input_box(
    input: &str,
    width: u16,
    theme: &Theme,
    layout: UiLayout,
) -> (Vec<Vec<Span>>, usize) {
    let prompt = format!("› {input}");
    if !layout.shows_input_chrome() {
        let content = wrap_text(&prompt, width);
        let caret_column = last_row_width(&content);
        return (
            content
                .into_iter()
                .map(|line| vec![styled(&line, theme.user)])
                .collect(),
            caret_column,
        );
    }
    let width = width.max(4) as usize;
    let inner = width.saturating_sub(4);
    let content = wrap_text(&prompt, inner as u16);
    let border_width = UnicodeWidthStr::width("│ ");
    let caret_column = border_width + last_row_width(&content);
    let rule = "─".repeat(inner + 2);
    let mut lines = vec![vec![styled(&format!("╭{rule}╮"), theme.muted)]];
    for line in content {
        let pad = inner.saturating_sub(UnicodeWidthStr::width(line.as_str()));
        lines.push(vec![
            styled("│ ", theme.muted),
            styled(&line, theme.user),
            styled(&format!("{} │", " ".repeat(pad)), theme.muted),
        ]);
    }
    lines.push(vec![styled(&format!("╰{rule}╯"), theme.muted)]);
    (lines, caret_column)
}

/// Display width of the last composer row — where the next character lands.
///
/// `wrap_text` always yields at least one row (an empty input wraps to `› `),
/// so the zero here is defensive rather than reachable.
fn last_row_width(content: &[String]) -> usize {
    content
        .last()
        .map_or(0, |line| UnicodeWidthStr::width(line.as_str()))
}

pub struct InputBehavior;

impl Behavior for InputBehavior {
    fn handle(
        &mut self,
        key: Key,
        screen: &mut Screen,
        registry: &CommandRegistry,
    ) -> Vec<UiEffect> {
        match key {
            Key::Char(character) => {
                screen.push_char_with_registry(character, registry);
                Vec::new()
            }
            Key::Backspace => {
                screen.pop_char_with_registry(registry);
                Vec::new()
            }
            Key::Enter => reduce_enter(screen, registry),
            _ => Vec::new(),
        }
    }
}

fn reduce_enter(screen: &mut Screen, registry: &CommandRegistry) -> Vec<UiEffect> {
    if let Some(item) = screen.palette_selected_item(registry) {
        match item {
            CompletionItem::Group(_) => {
                screen.palette_enter_with_registry(registry);
                return Vec::new();
            }
            CompletionItem::Command(command) => {
                if screen.palette_enter_with_registry(registry) {
                    return Vec::new();
                }
                return dispatch(
                    registry,
                    screen,
                    CommandInvocation::new(command, Vec::new()),
                )
                .unwrap_or_else(|error| {
                    screen.set_command_error(command::CommandParseError::InvalidArgument(
                        error.to_string(),
                    ));
                    Vec::new()
                });
            }
            CompletionItem::ArgumentValue { command, value } => {
                let descriptor = registry
                    .command(&command)
                    .expect("completion command exists");
                screen.set_input_with_registry(
                    format!("{} {}", descriptor.path().display(), value),
                    registry,
                );
            }
        }
    }

    if !screen.input.starts_with('/') {
        return screen
            .submit_input()
            .map_or_else(Vec::new, |input| vec![UiEffect::SubmitPrompt(input)]);
    }
    match command::parse(registry, screen.input_chars()) {
        Ok(invocation) => dispatch(registry, screen, invocation).unwrap_or_else(|error| {
            screen.set_command_error(command::CommandParseError::InvalidArgument(
                error.to_string(),
            ));
            Vec::new()
        }),
        Err(error) => {
            screen.set_command_error(error);
            Vec::new()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchError {
    UnknownCommand(CommandId),
    UnsupportedOrigin(CommandOrigin),
    InvalidInvocation(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuiltInCommand {
    Layout,
    Theme,
    Expand,
    Quit,
    Model,
}

enum DispatchPlan {
    Layout(UiLayout),
    Theme(String),
    Expand(Option<usize>),
    Quit,
    Model(String),
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for DispatchError {}

pub fn dispatch(
    registry: &CommandRegistry,
    screen: &mut Screen,
    invocation: CommandInvocation,
) -> Result<Vec<UiEffect>, DispatchError> {
    let descriptor = registry
        .command(invocation.command())
        .ok_or_else(|| DispatchError::UnknownCommand(invocation.command().clone()))?;
    if !matches!(descriptor.origin(), CommandOrigin::BuiltIn) {
        return Err(DispatchError::UnsupportedOrigin(
            descriptor.origin().clone(),
        ));
    }
    let kind = match invocation.command().as_str() {
        LAYOUT_COMMAND => BuiltInCommand::Layout,
        THEME_SELECT_COMMAND => BuiltInCommand::Theme,
        EXPAND_COMMAND => BuiltInCommand::Expand,
        QUIT_COMMAND => BuiltInCommand::Quit,
        MODEL_SELECT_COMMAND => BuiltInCommand::Model,
        _ => return Err(DispatchError::UnknownCommand(invocation.command().clone())),
    };
    let plan = match kind {
        BuiltInCommand::Layout => {
            let [ParsedArgument::Enum(value)] = invocation.arguments() else {
                return Err(DispatchError::InvalidInvocation(
                    "layout requires one value".into(),
                ));
            };
            let Some(layout) = UiLayout::from_label(value) else {
                return Err(DispatchError::InvalidInvocation(value.to_string()));
            };
            DispatchPlan::Layout(layout)
        }
        BuiltInCommand::Theme => {
            let [ParsedArgument::Enum(value)] = invocation.arguments() else {
                return Err(DispatchError::InvalidInvocation(
                    "theme requires one value".into(),
                ));
            };
            DispatchPlan::Theme(value.to_string())
        }
        BuiltInCommand::Expand => match invocation.arguments() {
            [] => DispatchPlan::Expand(None),
            [ParsedArgument::Unsigned(value)] => {
                DispatchPlan::Expand(Some(usize::try_from(*value).map_err(|_| {
                    DispatchError::InvalidInvocation("expand ordinal overflows usize".into())
                })?))
            }
            _ => {
                return Err(DispatchError::InvalidInvocation(
                    "expand accepts at most one integer".into(),
                ));
            }
        },
        BuiltInCommand::Quit => {
            if !invocation.arguments().is_empty() {
                return Err(DispatchError::InvalidInvocation(
                    "quit accepts no arguments".into(),
                ));
            }
            DispatchPlan::Quit
        }
        BuiltInCommand::Model => {
            let [ParsedArgument::Enum(id)] = invocation.arguments() else {
                return Err(DispatchError::InvalidInvocation(
                    "model requires one value".into(),
                ));
            };
            DispatchPlan::Model(id.to_string())
        }
    };

    let effects = match plan {
        DispatchPlan::Layout(layout) => {
            screen.clear_input_and_dismiss();
            if screen.set_layout(layout) {
                vec![UiEffect::SetLayout(layout), UiEffect::PersistPreferences]
            } else {
                Vec::new()
            }
        }
        DispatchPlan::Theme(slug) => {
            screen.clear_input_and_dismiss();
            vec![UiEffect::SetTheme { slug }, UiEffect::PersistPreferences]
        }
        DispatchPlan::Expand(ordinal) => {
            screen.clear_input_and_dismiss();
            match ordinal {
                Some(value) => {
                    screen.expand_tool(value);
                }
                None => {
                    screen.expand_latest();
                }
            }
            Vec::new()
        }
        DispatchPlan::Quit => {
            screen.clear_input_and_dismiss();
            vec![UiEffect::Quit]
        }
        DispatchPlan::Model(id) => {
            screen.clear_input_and_dismiss();
            // Mirror `Theme`: reflect the choice on the model now, then hand the
            // runner swap + config persistence to the runtime.
            screen.set_model(id.clone());
            screen.cement_session_metadata_update();
            vec![UiEffect::SetModel { id }, UiEffect::PersistPreferences]
        }
    };
    Ok(effects)
}

#[cfg(test)]
mod tests {
    use super::{DispatchError, dispatch};
    use crate::theme::{Theme, ThemeCatalog};
    use crate::ui::command::{
        ArgumentSchema, CommandDescriptor, CommandId, CommandInvocation, CommandOrigin,
        CommandPath, CommandRegistryBuilder, GroupDescriptor, GroupId, MODEL_SELECT_COMMAND,
        ParsedArgument, PluginId, builtin_registry, test_registry,
    };
    use crate::ui::contract::{Key, Reducer, UiEffect, UiEvent};
    use crate::ui::model::Screen;
    use crate::ui::state::UiState;
    use crate::ui::view::Region;
    use std::sync::Arc;

    #[test]
    fn dispatch_model_sets_screen_and_emits_switch_effect() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root");
        let catalog = ThemeCatalog::load(root);
        let mut models = std::collections::BTreeMap::new();
        models.insert(
            "opencode/deepseek-v4-flash-free".to_string(),
            pluto_engine::config::ModelConfig {
                provider: "opencode".to_string(),
                model: "deepseek-v4-flash-free".to_string(),
                max_context_size: Some(200_000),
            },
        );
        let registry = Arc::new(builtin_registry(&catalog, &models).unwrap());
        let mut screen = Screen::new();
        let effects = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(
                CommandId::new(MODEL_SELECT_COMMAND).unwrap(),
                vec![ParsedArgument::Enum(Arc::from(
                    "opencode/deepseek-v4-flash-free",
                ))],
            ),
        )
        .unwrap();
        assert_eq!(
            effects,
            vec![
                UiEffect::SetModel {
                    id: "opencode/deepseek-v4-flash-free".into()
                },
                UiEffect::PersistPreferences
            ]
        );
        assert_eq!(screen.model, "opencode/deepseek-v4-flash-free");
        assert!(screen.input_chars().is_empty());
    }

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
        assert!(state.screen().input_chars().is_empty());

        let mut state = UiState::new(registry);
        for key in [Key::Char('/'), Key::Char('e'), Key::Char('x'), Key::Enter] {
            let effects = state.reduce(UiEvent::Key(key));
            assert!(!effects.contains(&UiEffect::SubmitPrompt(String::new())));
        }
        assert!(state.screen().input_chars().is_empty());
    }

    #[test]
    fn enum_tab_completion_dismisses_and_selected_value_enters() {
        let registry = test_registry();
        let mut state = UiState::new(registry);
        for key in [Key::Char('/'), Key::Char('t'), Key::Tab] {
            state.reduce(UiEvent::Key(key));
        }
        assert_eq!(state.screen().input_chars(), "/theme ");
        assert!(
            state
                .screen()
                .palette()
                .is_some_and(|palette| palette.dismissed)
        );
    }

    #[test]
    fn command_errors_are_preserved_dismissed_and_cleared_by_editing() {
        let registry = test_registry();
        let mut state = UiState::new(registry);
        for key in [Key::Char('/'), Key::Char('n'), Key::Char('o'), Key::Enter] {
            state.reduce(UiEvent::Key(key));
        }
        assert_eq!(state.screen().input_chars(), "/no");
        assert!(state.screen().command_error().is_some());
        state.reduce(UiEvent::Key(Key::Esc));
        assert!(
            state
                .screen()
                .palette()
                .is_some_and(|palette| palette.dismissed)
        );
        state.reduce(UiEvent::Key(Key::Char('w')));
        assert!(state.screen().command_error().is_none());
        assert!(
            state
                .screen()
                .palette()
                .is_some_and(|palette| !palette.dismissed)
        );
    }

    #[test]
    fn command_error_renders_above_palette_footer() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.set_input_with_registry("/unknown", &registry);
        screen.set_command_error(crate::ui::command::CommandParseError::UnknownCommand(
            "unknown".into(),
        ));
        let frame =
            crate::ui::view::layout_with_registry(&screen, 80, 24, &Theme::dark(), &registry);
        let palette = frame
            .lines
            .iter()
            .filter(|line| line.region == Region::Palette)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>();
        let error = palette
            .iter()
            .position(|line| line.starts_with("  error:"))
            .unwrap();
        let footer = palette
            .iter()
            .position(|line| line.starts_with("↑↓ move"))
            .unwrap();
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
        screen.push_char_with_registry('/', &registry);
        assert!(screen.palette_enter_with_registry(&registry));
        assert!(screen.palette_enter_with_registry(&registry));
        assert_eq!(screen.input_chars(), "/plugin git ");
        assert_eq!(screen.palette_candidates_with_registry(&registry).len(), 1);
        assert!(screen.input_chars().split_whitespace().count() < 3);
        let parsed = crate::ui::command::parse(&registry, "/plugin git commit").unwrap();
        assert_eq!(parsed.command().as_str(), "pluto.test.commit");
    }

    #[test]
    fn unsupported_and_invalid_dispatches_are_atomic() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.input = "/layout".into();
        let layout = CommandId::new(super::LAYOUT_COMMAND).unwrap();
        let invalid = CommandInvocation::new(layout, Vec::new());
        assert!(matches!(
            dispatch(&registry, &mut screen, invalid),
            Err(DispatchError::InvalidInvocation(_))
        ));
        assert_eq!(screen.input_chars(), "/layout");

        let plugin = PluginId::new("acme").unwrap();
        let descriptor = CommandDescriptor::new(
            CommandId::new("plugin.acme.run").unwrap(),
            CommandPath::new(["run"]).unwrap(),
            "plugin command",
            ArgumentSchema::None,
            CommandOrigin::Plugin(plugin),
        )
        .unwrap();
        let plugin_registry = CommandRegistryBuilder::new()
            .command(descriptor)
            .build()
            .unwrap();
        let invocation = CommandInvocation::new(CommandId::new("plugin.acme.run").unwrap(), vec![]);
        screen.input = "/run".into();
        assert!(matches!(
            dispatch(&plugin_registry, &mut screen, invocation),
            Err(DispatchError::UnsupportedOrigin(_))
        ));
        assert_eq!(screen.input_chars(), "/run");
    }

    #[test]
    fn empty_catalog_keeps_startup_registry_valid_without_theme_command() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("missing-theme-root");
        let catalog = ThemeCatalog::load(root);
        let registry = builtin_registry(&catalog, &std::collections::BTreeMap::new()).unwrap();
        assert!(
            registry
                .command_by_str(super::THEME_SELECT_COMMAND)
                .is_none()
        );
        assert!(registry.command_by_str(super::QUIT_COMMAND).is_some());
    }
}
