//! Crate-private controller logic for prompt submission and built-in commands.

use std::fmt;

use super::{
    ACTIVITY_COMMAND, AGENT_SELECT_COMMAND, CLEAR_COMMAND, COMPACT_COMMAND, CommandId,
    CommandInvocation, CommandOrigin, CommandRegistry, CompletionItem, EXPAND_COMMAND,
    LAYOUT_COMMAND, MODEL_SAVE_COMMAND, MODEL_SELECT_COMMAND, PERMISSIONS_COMMAND,
    PROVIDER_ADD_COMMAND, ParsedArgument, QUIT_COMMAND, RESUME_COMMAND, THEME_SELECT_COMMAND,
    YOLO_COMMAND,
};
use crate::ui::contract::UiEffect;
use crate::ui::model::{ActivityDetail, Screen, UiLayout};
use pluto_engine::config::CompactionMode;

/// Submit the composer contents, resolving an active palette selection before
/// parsing raw slash-command input.
pub(crate) fn submit(screen: &mut Screen, registry: &CommandRegistry) -> Vec<UiEffect> {
    if screen.input_chars() == "/statusline" {
        screen.open_statusline_editor();
        return Vec::new();
    }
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
                    screen.set_command_error(super::CommandParseError::InvalidArgument(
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
        // Refused before `submit_input`, so the prompt is never cemented or
        // persisted: there is no turn behind it, and the engine would answer
        // it with `unknown provider` rather than with anything useful.
        if let Some(block) = screen.prompt_block() {
            screen.refuse_blocked_prompt(block);
            return Vec::new();
        }
        if screen.is_busy() {
            return screen
                .submit_steer()
                .map_or_else(Vec::new, |request| vec![UiEffect::SubmitSteer(request)]);
        }
        return screen
            .submit_input()
            .map_or_else(Vec::new, |input| vec![UiEffect::SubmitPrompt(input)]);
    }
    match super::parse(registry, screen.input_chars()) {
        Ok(invocation) => dispatch(registry, screen, invocation).unwrap_or_else(|error| {
            screen.set_command_error(super::CommandParseError::InvalidArgument(error.to_string()));
            Vec::new()
        }),
        Err(error) => {
            screen.set_command_error(error);
            Vec::new()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DispatchError {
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
    Model { persist: bool },
    Agent,
    ProviderAdd,
    Resume,
    Permissions,
    Clear,
    Yolo,
    Activity,
    Compact,
}

enum DispatchPlan {
    Layout(UiLayout),
    Theme(String),
    Expand(Option<usize>),
    Quit,
    Model { id: String, persist: bool },
    Agent(String),
    ProviderAdd,
    Resume,
    Permissions,
    Clear,
    Yolo,
    Activity(ActivityDetail),
    Compact(CompactionMode),
}

impl fmt::Display for DispatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for DispatchError {}

pub(crate) fn dispatch(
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
        MODEL_SELECT_COMMAND => BuiltInCommand::Model { persist: false },
        MODEL_SAVE_COMMAND => BuiltInCommand::Model { persist: true },
        AGENT_SELECT_COMMAND => BuiltInCommand::Agent,
        PROVIDER_ADD_COMMAND => BuiltInCommand::ProviderAdd,
        RESUME_COMMAND => BuiltInCommand::Resume,
        PERMISSIONS_COMMAND => BuiltInCommand::Permissions,
        CLEAR_COMMAND => BuiltInCommand::Clear,
        YOLO_COMMAND => BuiltInCommand::Yolo,
        ACTIVITY_COMMAND => BuiltInCommand::Activity,
        COMPACT_COMMAND => BuiltInCommand::Compact,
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
        BuiltInCommand::Model { persist } => {
            let [ParsedArgument::Enum(id)] = invocation.arguments() else {
                return Err(DispatchError::InvalidInvocation(
                    "model requires one value".into(),
                ));
            };
            DispatchPlan::Model {
                id: id.to_string(),
                persist,
            }
        }
        BuiltInCommand::Agent => {
            let [ParsedArgument::Enum(name)] = invocation.arguments() else {
                return Err(DispatchError::InvalidInvocation(
                    "agent requires one value".into(),
                ));
            };
            DispatchPlan::Agent(name.to_string())
        }
        BuiltInCommand::ProviderAdd => {
            if !invocation.arguments().is_empty() {
                return Err(DispatchError::InvalidInvocation(
                    "provider add accepts no arguments".into(),
                ));
            }
            DispatchPlan::ProviderAdd
        }
        BuiltInCommand::Resume => {
            if !invocation.arguments().is_empty() {
                return Err(DispatchError::InvalidInvocation(
                    "resume accepts no arguments".into(),
                ));
            }
            DispatchPlan::Resume
        }
        BuiltInCommand::Permissions => {
            if !invocation.arguments().is_empty() {
                return Err(DispatchError::InvalidInvocation(
                    "permissions accepts no arguments".into(),
                ));
            }
            DispatchPlan::Permissions
        }
        BuiltInCommand::Clear => {
            if !invocation.arguments().is_empty() {
                return Err(DispatchError::InvalidInvocation(
                    "clear accepts no arguments".into(),
                ));
            }
            DispatchPlan::Clear
        }
        BuiltInCommand::Yolo => {
            if !invocation.arguments().is_empty() {
                return Err(DispatchError::InvalidInvocation(
                    "yolo accepts no arguments".into(),
                ));
            }
            DispatchPlan::Yolo
        }
        BuiltInCommand::Activity => {
            let [ParsedArgument::Enum(value)] = invocation.arguments() else {
                return Err(DispatchError::InvalidInvocation(
                    "activity requires one value".into(),
                ));
            };
            let Some(detail) = ActivityDetail::from_label(value) else {
                return Err(DispatchError::InvalidInvocation(value.to_string()));
            };
            DispatchPlan::Activity(detail)
        }
        BuiltInCommand::Compact => {
            let [ParsedArgument::Enum(value)] = invocation.arguments() else {
                return Err(DispatchError::InvalidInvocation(
                    "compact requires auto or off".into(),
                ));
            };
            DispatchPlan::Compact(match value.as_ref() {
                "auto" => CompactionMode::Auto,
                "off" => CompactionMode::Off,
                _ => return Err(DispatchError::InvalidInvocation(value.to_string())),
            })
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
                Some(value) => screen.expand_tool(value),
                None => screen.expand_latest(),
            };
            Vec::new()
        }
        DispatchPlan::Quit => {
            screen.clear_input_and_dismiss();
            vec![UiEffect::Quit]
        }
        DispatchPlan::Model { id, persist } => {
            screen.clear_input_and_dismiss();
            // The engine must accept the switch before the screen or persisted
            // preferences can move. Its acknowledgement returns through the
            // agent event channel and is reduced as the commit event.
            //
            // Session-scoped unless `--save` was given: a switch is an
            // experiment by default, and `config.toml` stays the user's to
            // edit. See the picker's key handling in `ui::overlay`.
            screen
                .request_model_switch(id, None, persist)
                .into_iter()
                .collect()
        }
        DispatchPlan::Agent(name) => {
            screen.clear_input_and_dismiss();
            // Same rule as the model switch: the engine acknowledges before the
            // screen moves. It may answer "queued" rather than "accepted".
            screen
                .request_agent_switch(name, true)
                .into_iter()
                .collect()
        }
        DispatchPlan::ProviderAdd => {
            screen.open_provider_setup();
            Vec::new()
        }
        DispatchPlan::Resume => {
            // The picker opens once the runtime reports the stored sessions
            // (an async read the reducer cannot perform), so the composer and
            // palette are dismissed here and the overlay lands on the result.
            screen.clear_input_and_dismiss();
            vec![UiEffect::OpenResumePicker]
        }
        DispatchPlan::Permissions => {
            // Same split as `/resume`: the grant list is an async store read,
            // so the overlay opens on the runtime's answer.
            screen.clear_input_and_dismiss();
            vec![UiEffect::OpenPermissionsPicker]
        }
        DispatchPlan::Clear => {
            screen.clear_input_and_dismiss();
            // The reducer drops the transcript but keeps the session header;
            // the runtime's `ClearTranscript` effect replays only what remains.
            screen.clear_transcript();
            vec![UiEffect::ClearTranscript]
        }
        DispatchPlan::Yolo => {
            screen.clear_input_and_dismiss();
            let enabled = screen.toggle_auto_approve();
            vec![UiEffect::SetAutoApprove(enabled)]
        }
        DispatchPlan::Activity(detail) => {
            screen.clear_input_and_dismiss();
            screen
                .set_activity_detail(detail)
                .then_some(UiEffect::PersistPreferences)
                .into_iter()
                .collect()
        }
        DispatchPlan::Compact(mode) => {
            screen.clear_input_and_dismiss();
            let label = match mode {
                CompactionMode::Auto => "auto",
                CompactionMode::Off => "off",
            };
            screen.on_event(pluto_engine::agent::AgentEvent::Notice(format!(
                "Context compaction set to {label}; applies to the next provider request. Explicit agent max_history_bytes caps still apply."
            )));
            vec![UiEffect::SetCompaction(mode)]
        }
    };
    Ok(effects)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{DispatchError, dispatch};
    use crate::ui::command::{
        AGENT_SELECT_COMMAND, ArgumentSchema, CLEAR_COMMAND, CommandDescriptor, CommandId,
        CommandInvocation, CommandOrigin, CommandPath, CommandRegistryBuilder, MODEL_SAVE_COMMAND,
        MODEL_SELECT_COMMAND, PROVIDER_ADD_COMMAND, ParsedArgument, PluginId, RESUME_COMMAND,
        YOLO_COMMAND, builtin_registry, test_registry,
    };
    use crate::ui::contract::UiEffect;
    use crate::ui::model::{CementedItem, LiveContent, Screen};
    use crate::ui::provider_setup::ProviderOption;
    use pluto_tui::theme::ThemeCatalog;

    /// `/agent <name>` must behave exactly like `/model`: ask the engine, and
    /// leave the screen showing the old agent until the answer comes back.
    #[test]
    fn dispatch_agent_requests_switch_without_mutating_screen() {
        let registry = test_registry();
        let mut screen = Screen::new();

        let effects = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(
                CommandId::new(AGENT_SELECT_COMMAND).unwrap(),
                vec![ParsedArgument::Enum(Arc::from("plan"))],
            ),
        )
        .expect("agent dispatch");

        assert_eq!(
            effects,
            vec![UiEffect::RequestAgentSwitch {
                name: "plan".to_string(),
                persist: true
            }]
        );
        assert_eq!(screen.agent, "build");
    }

    #[test]
    fn dispatch_agent_without_a_value_is_an_invalid_invocation() {
        let registry = test_registry();
        let mut screen = Screen::new();

        let error = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(CommandId::new(AGENT_SELECT_COMMAND).unwrap(), Vec::new()),
        )
        .expect_err("agent requires a value");

        assert!(matches!(error, DispatchError::InvalidInvocation(_)));
    }

    #[test]
    fn dispatch_provider_add_opens_the_credential_setup_without_an_effect() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.set_provider_catalog(vec![ProviderOption::new(
            "openrouter",
            "Hundreds of models",
            true,
            false,
        )]);
        screen.input = "/provider add".to_string();

        let effects = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(CommandId::new(PROVIDER_ADD_COMMAND).unwrap(), Vec::new()),
        )
        .expect("provider dispatch");

        assert!(effects.is_empty());
        assert!(screen.provider_setup().is_some());
        assert!(screen.input_chars().is_empty());
    }

    /// `/resume` opens the async session picker and consumes the composer.
    /// The overlay itself arrives when the runtime reports the stored sessions;
    /// the dispatch only has to ask, atomically, and clear the command line.
    #[test]
    fn dispatch_resume_emits_the_picker_effect_and_consumes_the_command() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.input = "/resume".to_string();

        let effects = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(CommandId::new(RESUME_COMMAND).unwrap(), Vec::new()),
        )
        .expect("resume dispatch");

        assert_eq!(effects, vec![UiEffect::OpenResumePicker]);
        assert!(screen.input_chars().is_empty());
    }

    #[test]
    fn dispatch_resume_rejects_arguments_atomically() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.input = "/resume extra".to_string();

        assert!(matches!(
            dispatch(
                &registry,
                &mut screen,
                CommandInvocation::new(
                    CommandId::new(RESUME_COMMAND).unwrap(),
                    vec![ParsedArgument::Unsigned(1)],
                ),
            ),
            Err(DispatchError::InvalidInvocation(_))
        ));
        assert_eq!(screen.input_chars(), "/resume extra");
    }

    #[test]
    fn dispatch_model_requests_switch_without_mutating_screen() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root");
        let catalog = ThemeCatalog::load(root);
        let mut models = std::collections::BTreeMap::new();
        models.insert(
            "opencode/deepseek-v4-flash-free".to_string(),
            pluto_engine::config::ModelDescriptor {
                id: "opencode/deepseek-v4-flash-free".to_string(),
                provider: "opencode".to_string(),
                wire_model: "deepseek-v4-flash-free".to_string(),
                display_name: None,
                capabilities: Vec::new(),
                support_efforts: Vec::new(),
                max_context_size: Some(200_000),
                max_output_size: None,
                reasoning_key: None,
                ..Default::default()
            },
        );
        let registry = Arc::new(builtin_registry(&catalog, &models, &[]).unwrap());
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
            vec![UiEffect::RequestModelSwitch {
                id: "opencode/deepseek-v4-flash-free".into(),
                reasoning_effort: None,
                persist: false,
            }]
        );
        assert!(
            screen.model.is_empty(),
            "the request is not an optimistic commit"
        );
        assert!(screen.input_chars().is_empty());

        // `/model save` is the same switch with the opposite scope. Asserted
        // beside its sibling so the pair cannot silently converge.
        //
        // A fresh screen: only one switch may be in flight at a time, so
        // reusing the one above would return no effects and assert nothing.
        let mut screen = Screen::new();
        let saved = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(
                CommandId::new(MODEL_SAVE_COMMAND).unwrap(),
                vec![ParsedArgument::Enum(Arc::from(
                    "opencode/deepseek-v4-flash-free",
                ))],
            ),
        )
        .unwrap();
        assert_eq!(
            saved,
            vec![UiEffect::RequestModelSwitch {
                id: "opencode/deepseek-v4-flash-free".into(),
                reasoning_effort: None,
                persist: true,
            }]
        );
    }

    #[test]
    fn unsupported_and_invalid_dispatches_are_atomic() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.input = "/layout".into();
        let invalid =
            CommandInvocation::new(CommandId::new(super::LAYOUT_COMMAND).unwrap(), vec![]);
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
        let registry = builtin_registry(&catalog, &std::collections::BTreeMap::new(), &[]).unwrap();
        assert!(
            registry
                .command_by_str(super::THEME_SELECT_COMMAND)
                .is_none()
        );
        assert!(registry.command_by_str(super::QUIT_COMMAND).is_some());
    }

    #[test]
    fn dispatch_clear_keeps_the_header_and_emits_clear_effect() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.set_model("opencode/deepseek-v4-flash-free".to_string());
        screen.start_session("session-id", "stable tip");
        screen.cemented.push(CementedItem::new(
            2,
            LiveContent::Echo("old conversation".to_string()),
        ));
        screen.input = "/clear".into();

        let effects = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(CommandId::new(CLEAR_COMMAND).unwrap(), vec![]),
        )
        .unwrap();

        assert_eq!(effects, vec![UiEffect::ClearTranscript]);
        assert_eq!(screen.cemented.len(), 1, "only the session header survives");
        assert!(matches!(
            screen.cemented[0].content,
            LiveContent::SessionHeader { .. }
        ));
        assert_eq!(
            screen.model, "opencode/deepseek-v4-flash-free",
            "the model is preserved"
        );
        assert!(
            screen.input_chars().is_empty(),
            "the command line is consumed"
        );
    }

    #[test]
    fn clear_dispatch_rejects_arguments_atomically() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.input = "/clear extra".into();
        let invocation = CommandInvocation::new(
            CommandId::new(CLEAR_COMMAND).unwrap(),
            vec![ParsedArgument::Unsigned(7)],
        );
        assert!(matches!(
            dispatch(&registry, &mut screen, invocation),
            Err(DispatchError::InvalidInvocation(_))
        ));
        assert_eq!(screen.input_chars(), "/clear extra");
        assert!(screen.cemented.is_empty());
    }

    #[test]
    fn dispatch_yolo_enables_auto_approval_and_consumes_the_command() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.start_session("session-id", "stable tip");
        screen.input = "/yolo".into();

        let effects = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(CommandId::new(YOLO_COMMAND).unwrap(), vec![]),
        )
        .unwrap();

        assert_eq!(effects, vec![UiEffect::SetAutoApprove(true)]);
        assert!(screen.auto_approve);
        assert!(screen.input_chars().is_empty());
        assert!(screen.cemented.iter().any(|item| {
            matches!(
                &item.content,
                crate::ui::model::LiveContent::SessionUpdate(message)
                    if message == "Automatic approvals enabled"
            )
        }));

        screen.input = "/yolo".into();
        let effects = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(CommandId::new(YOLO_COMMAND).unwrap(), vec![]),
        )
        .unwrap();

        assert_eq!(effects, vec![UiEffect::SetAutoApprove(false)]);
        assert!(!screen.auto_approve);
        assert!(screen.cemented.iter().any(|item| {
            matches!(
                &item.content,
                crate::ui::model::LiveContent::SessionUpdate(message)
                    if message == "Automatic approvals disabled"
            )
        }));
    }

    #[test]
    fn yolo_dispatch_rejects_arguments_atomically() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.input = "/yolo extra".into();

        assert!(matches!(
            dispatch(
                &registry,
                &mut screen,
                CommandInvocation::new(
                    CommandId::new(YOLO_COMMAND).unwrap(),
                    vec![ParsedArgument::Unsigned(1)],
                ),
            ),
            Err(DispatchError::InvalidInvocation(_))
        ));
        assert!(!screen.auto_approve);
        assert_eq!(screen.input_chars(), "/yolo extra");
    }
}
