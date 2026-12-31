//! Crate-private controller logic for prompt submission and built-in commands.

use std::fmt;

use super::{
    ACTIVITY_COMMAND, AGENT_SELECT_COMMAND, BACKGROUND_JOBS_COMMAND, CLEAR_COMMAND,
    COMPACT_COMMAND, CONTEXT_COMMAND, CommandId, CommandInvocation, CommandOrigin, CommandRegistry,
    CompletionItem, DIFF_COMMAND, EXPAND_COMMAND, LAYOUT_COMMAND, MCP_COMMAND,
    MODEL_REFRESH_COMMAND, MODEL_SAVE_COMMAND, MODEL_SELECT_COMMAND, PERMISSIONS_COMMAND,
    PROVIDER_ADD_COMMAND, ParsedArgument, QUIT_COMMAND, RESUME_COMMAND, SUBAGENTS_COMMAND,
    THEME_SELECT_COMMAND, YOLO_COMMAND,
};
use crate::ui::command::availability::AvailabilityFacts;
use crate::ui::contract::UiEffect;
use crate::ui::screen::Screen;
use crate::ui::screen::statusline::UiLayout;
use crate::ui::transcript::ActivityDetail;
use pluto_engine::config::CompactionMode;

/// Submit the composer contents, resolving an active palette selection before
/// parsing raw slash-command input.
pub(crate) fn submit(screen: &mut Screen, registry: &CommandRegistry) -> Vec<UiEffect> {
    if screen.composer().text() == "/statusline" {
        screen.open_statusline_editor();
        return Vec::new();
    }
    let facts = AvailabilityFacts::new(screen.turn().is_busy(), screen.turn().is_cancelling());
    if let Some(item) = screen.composer().palette_selected_item(registry) {
        if matches!(
            screen
                .composer()
                .palette_item_availability(registry, &item, facts),
            crate::ui::command::CommandAvailability::Refused(_)
        ) {
            return Vec::new();
        }
        match item {
            CompletionItem::Group(_) => {
                screen.palette_enter_with_registry(registry);
                return Vec::new();
            }
            CompletionItem::Command(command) => {
                if screen.palette_enter_with_registry(registry) {
                    if command.as_str() == MODEL_SELECT_COMMAND {
                        return dispatch(
                            registry,
                            screen,
                            CommandInvocation::new(command, Vec::new()),
                        )
                        .unwrap_or_else(|error| {
                            screen.composer_mut().set_command_error(
                                super::CommandParseError::InvalidArgument(error.to_string()),
                            );
                            Vec::new()
                        });
                    }
                    return Vec::new();
                }
                return dispatch(
                    registry,
                    screen,
                    CommandInvocation::new(command, Vec::new()),
                )
                .unwrap_or_else(|error| {
                    screen.composer_mut().set_command_error(
                        super::CommandParseError::InvalidArgument(error.to_string()),
                    );
                    Vec::new()
                });
            }
            CompletionItem::ArgumentValue { command, value } => {
                // See `complete()`: a completion naming a command the registry
                // does not hold leaves the typed text alone rather than
                // panicking inside the reducer.
                let Some(descriptor) = registry.command(&command) else {
                    return Vec::new();
                };
                let facts =
                    AvailabilityFacts::new(screen.turn().is_busy(), screen.turn().is_cancelling());
                screen.composer_mut().set_input_with_registry(
                    format!("{} {}", descriptor.path().display(), value),
                    registry,
                    facts,
                );
            }
        }
    }

    // A slash that has no candidate is explicitly plain
    // prompt text. The palette says this is what Enter will do; keeping the
    // transition here, at the real reducer entry point, makes that promise
    // true instead of leaving the user with a command-parse error.
    if screen.composer().palette_root_no_match(registry) {
        return screen
            .submit_input()
            .map_or_else(Vec::new, |input| vec![UiEffect::SubmitPrompt(input)]);
    }

    if !screen.composer().text().starts_with('/') {
        // Refused before `submit_input`, so the prompt is never cemented or
        // persisted: there is no turn behind it, and the engine would answer
        // it with `unknown provider` rather than with anything useful.
        if let Some(block) = screen.composer().block() {
            screen.refuse_blocked_prompt(block);
            return Vec::new();
        }
        if screen.turn().is_busy() {
            return screen
                .submit_steer()
                .map_or_else(Vec::new, |request| vec![UiEffect::SubmitSteer(request)]);
        }
        return screen
            .submit_input()
            .map_or_else(Vec::new, |input| vec![UiEffect::SubmitPrompt(input)]);
    }
    match super::parse(registry, screen.composer().text()) {
        Ok(invocation) => dispatch(registry, screen, invocation).unwrap_or_else(|error| {
            screen
                .composer_mut()
                .set_command_error(super::CommandParseError::InvalidArgument(error.to_string()));
            Vec::new()
        }),
        Err(error) => {
            screen.composer_mut().set_command_error(error);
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

enum DispatchPlan {
    Layout(UiLayout),
    Theme(String),
    Expand(Option<usize>),
    Quit,
    Model { id: String, persist: bool },
    ModelPicker,
    RefreshModels(pluto_engine::models::RefreshScope),
    Agent(String),
    ProviderAdd,
    Resume,
    Subagents,
    Permissions,
    BackgroundJobs,
    Diff(Option<String>),
    Clear,
    Yolo,
    Activity(ActivityDetail),
    Context,
    Mcp,
    Compact(CompactionMode),
}

impl fmt::Display for DispatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for DispatchError {}

/// The single enum argument a command was registered to take.
///
/// `parse` already rejected a wrong argument count against the schema, so
/// reaching the error here means the registry and this dispatcher disagree
/// about the command's shape — hence a message naming the command rather than
/// the user's input.
fn one_value<'a>(
    invocation: &'a CommandInvocation,
    mismatch: &str,
) -> Result<&'a str, DispatchError> {
    let [ParsedArgument::Enum(value)] = invocation.arguments() else {
        return Err(DispatchError::InvalidInvocation(mismatch.into()));
    };
    Ok(value)
}

fn optional_value<'a>(
    invocation: &'a CommandInvocation,
    mismatch: &str,
) -> Result<Option<&'a str>, DispatchError> {
    match invocation.arguments() {
        [] => Ok(None),
        [ParsedArgument::Enum(value)] => Ok(Some(value)),
        _ => Err(DispatchError::InvalidInvocation(mismatch.into())),
    }
}

fn no_arguments(invocation: &CommandInvocation, mismatch: &str) -> Result<(), DispatchError> {
    if invocation.arguments().is_empty() {
        Ok(())
    } else {
        Err(DispatchError::InvalidInvocation(mismatch.into()))
    }
}

fn registered_model_value(
    registry: &CommandRegistry,
    invocation: &CommandInvocation,
    mismatch: &str,
) -> Result<String, DispatchError> {
    let value = one_value(invocation, mismatch)?;
    let descriptor = registry
        .command(invocation.command())
        .ok_or_else(|| DispatchError::UnknownCommand(invocation.command().clone()))?;
    let valid = match descriptor.schema() {
        super::ArgumentSchema::Enum(schema) | super::ArgumentSchema::OptionalEnum(schema) => {
            schema.canonical(value)
        }
        _ => None,
    };
    valid
        .map(str::to_string)
        .ok_or_else(|| DispatchError::InvalidInvocation(value.to_string()))
}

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
    // Classified once, straight from `&str` to `DispatchPlan`. An intermediate
    // `BuiltInCommand` enum would mirror `DispatchPlan` name for name and order
    // while carrying nothing the string does not.
    let plan = match invocation.command().as_str() {
        LAYOUT_COMMAND => {
            let value = one_value(&invocation, "layout requires one value")?;
            let Some(layout) = UiLayout::from_label(value) else {
                return Err(DispatchError::InvalidInvocation(value.to_string()));
            };
            DispatchPlan::Layout(layout)
        }
        THEME_SELECT_COMMAND => {
            DispatchPlan::Theme(one_value(&invocation, "theme requires one value")?.to_string())
        }
        EXPAND_COMMAND => match invocation.arguments() {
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
        QUIT_COMMAND => {
            no_arguments(&invocation, "quit accepts no arguments")?;
            DispatchPlan::Quit
        }
        MODEL_SELECT_COMMAND => match invocation.arguments() {
            [] => DispatchPlan::ModelPicker,
            [_] => DispatchPlan::Model {
                id: registered_model_value(registry, &invocation, "model requires one value")?,
                persist: true,
            },
            _ => {
                return Err(DispatchError::InvalidInvocation(
                    "model requires one value".into(),
                ));
            }
        },
        MODEL_SAVE_COMMAND => DispatchPlan::Model {
            id: registered_model_value(registry, &invocation, "model save requires one value")?,
            persist: false,
        },
        MODEL_REFRESH_COMMAND => {
            let provider = optional_value(&invocation, "model refresh accepts one provider")?;
            DispatchPlan::RefreshModels(provider.map_or(
                pluto_engine::models::RefreshScope::All,
                |provider| {
                    pluto_engine::models::RefreshScope::Provider(
                        pluto_engine::models::ProviderId::from(provider),
                    )
                },
            ))
        }
        AGENT_SELECT_COMMAND => {
            DispatchPlan::Agent(one_value(&invocation, "agent requires one value")?.to_string())
        }
        PROVIDER_ADD_COMMAND => {
            no_arguments(&invocation, "provider add accepts no arguments")?;
            DispatchPlan::ProviderAdd
        }
        RESUME_COMMAND => {
            no_arguments(&invocation, "resume accepts no arguments")?;
            DispatchPlan::Resume
        }
        SUBAGENTS_COMMAND => {
            no_arguments(&invocation, "subagents accepts no arguments")?;
            DispatchPlan::Subagents
        }
        PERMISSIONS_COMMAND => {
            no_arguments(&invocation, "permissions accepts no arguments")?;
            DispatchPlan::Permissions
        }
        BACKGROUND_JOBS_COMMAND => {
            no_arguments(&invocation, "bg accepts no arguments")?;
            DispatchPlan::BackgroundJobs
        }
        DIFF_COMMAND => match invocation.arguments() {
            [] => DispatchPlan::Diff(None),
            [ParsedArgument::Text(path)] => DispatchPlan::Diff(Some(path.clone())),
            _ => {
                return Err(DispatchError::InvalidInvocation(
                    "diff accepts at most one path".into(),
                ));
            }
        },
        CLEAR_COMMAND => {
            no_arguments(&invocation, "clear accepts no arguments")?;
            DispatchPlan::Clear
        }
        YOLO_COMMAND => {
            no_arguments(&invocation, "yolo accepts no arguments")?;
            DispatchPlan::Yolo
        }
        ACTIVITY_COMMAND => {
            let value = one_value(&invocation, "activity requires one value")?;
            let Some(detail) = ActivityDetail::from_label(value) else {
                return Err(DispatchError::InvalidInvocation(value.to_string()));
            };
            DispatchPlan::Activity(detail)
        }
        CONTEXT_COMMAND => {
            no_arguments(&invocation, "context accepts no arguments")?;
            DispatchPlan::Context
        }
        MCP_COMMAND => {
            no_arguments(&invocation, "mcp accepts no arguments")?;
            DispatchPlan::Mcp
        }
        COMPACT_COMMAND => {
            let value = one_value(&invocation, "compact requires summarize, trim, or off")?;
            let Some(mode) = CompactionMode::parse(value) else {
                return Err(DispatchError::InvalidInvocation(value.to_string()));
            };
            DispatchPlan::Compact(mode)
        }
        _ => return Err(DispatchError::UnknownCommand(invocation.command().clone())),
    };

    let effects = match plan {
        DispatchPlan::Layout(layout) => {
            screen.composer_mut().clear_input_and_dismiss();
            if screen.set_layout(layout) {
                vec![UiEffect::SetLayout(layout), UiEffect::PersistPreferences]
            } else {
                Vec::new()
            }
        }
        DispatchPlan::Theme(slug) => {
            screen.composer_mut().clear_input_and_dismiss();
            vec![UiEffect::SetTheme { slug }, UiEffect::PersistPreferences]
        }
        DispatchPlan::Expand(ordinal) => {
            screen.composer_mut().clear_input_and_dismiss();
            match ordinal {
                Some(value) => screen.expand_tool(value),
                None => screen.expand_latest(),
            };
            Vec::new()
        }
        DispatchPlan::Quit => {
            screen.composer_mut().clear_input_and_dismiss();
            vec![UiEffect::Quit]
        }
        DispatchPlan::Model { id, persist } => {
            screen.composer_mut().clear_input_and_dismiss();
            // The engine must accept the switch before the screen or persisted
            // preferences can move. Its acknowledgement returns through the
            // agent event channel and is reduced as the commit event.
            //
            // `/model` persists the switch as the new default; `/model save`
            // is session-only. See the picker's key handling in `ui::overlay`.
            screen
                .prepare_overlay_effect(UiEffect::RequestModelSwitch {
                    id,
                    reasoning_effort: None,
                    persist,
                })
                .into_iter()
                .collect()
        }
        DispatchPlan::ModelPicker => {
            screen.open_model_picker();
            if !screen.model_refresh().enabled() {
                return Ok(Vec::new());
            }
            screen.begin_model_refresh();
            vec![UiEffect::RefreshModels {
                scope: pluto_engine::models::RefreshScope::All,
                reason: pluto_engine::models::RefreshReason::PickerOpen,
            }]
        }
        DispatchPlan::RefreshModels(scope) => {
            screen.composer_mut().clear_input_and_dismiss();
            if !screen.model_refresh().enabled() {
                return Ok(Vec::new());
            }
            screen.begin_model_refresh();
            vec![UiEffect::RefreshModels {
                scope,
                reason: pluto_engine::models::RefreshReason::Command,
            }]
        }
        DispatchPlan::Agent(name) => {
            screen.composer_mut().clear_input_and_dismiss();
            // Same rule as the model switch: the engine acknowledges before the
            // screen moves. It may answer "queued" rather than "accepted".
            screen
                .prepare_overlay_effect(UiEffect::RequestAgentSwitch {
                    name,
                    persist: true,
                })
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
            screen.composer_mut().clear_input_and_dismiss();
            vec![UiEffect::OpenResumePicker]
        }
        DispatchPlan::Subagents => {
            screen.composer_mut().clear_input_and_dismiss();
            screen.open_subagent_picker();
            Vec::new()
        }
        DispatchPlan::Diff(path) => {
            screen.composer_mut().clear_input_and_dismiss();
            // The /diff blocks are rendered by the runtime from the engine's
            // change ledger; dispatch only asks, and the blocks arrive as
            // `UiCommand::DiffScanned`.
            vec![UiEffect::Diff { path }]
        }
        DispatchPlan::Permissions => {
            // Same split as `/resume`: the grant list is an async store read,
            // so the overlay opens on the runtime's answer.
            screen.composer_mut().clear_input_and_dismiss();
            vec![UiEffect::OpenPermissionsPicker]
        }
        DispatchPlan::BackgroundJobs => {
            screen.composer_mut().clear_input_and_dismiss();
            vec![UiEffect::OpenBackgroundJobs]
        }
        DispatchPlan::Clear => {
            screen.composer_mut().clear_input_and_dismiss();
            // The reducer drops the transcript but keeps the session header;
            // the runtime's `ClearTranscript` effect replays only what remains.
            screen.clear_transcript();
            vec![UiEffect::ClearTranscript]
        }
        DispatchPlan::Yolo => {
            screen.composer_mut().clear_input_and_dismiss();
            let enabled = screen.toggle_auto_approve();
            vec![UiEffect::SetAutoApprove(enabled)]
        }
        DispatchPlan::Activity(detail) => {
            screen.composer_mut().clear_input_and_dismiss();
            screen
                .set_activity_detail(detail)
                .then_some(UiEffect::PersistPreferences)
                .into_iter()
                .collect()
        }
        DispatchPlan::Context => {
            screen.composer_mut().clear_input_and_dismiss();
            // This is informational while a turn may still be running, so it
            // follows the progress path and does not release the composer.
            let report = screen.context_report();
            screen.on_progress(report);
            Vec::new()
        }
        DispatchPlan::Mcp => {
            screen.composer_mut().clear_input_and_dismiss();
            vec![UiEffect::ShowMcpServers]
        }
        DispatchPlan::Compact(mode) => {
            screen.composer_mut().clear_input_and_dismiss();
            screen.set_compaction_mode(mode);
            let label = mode.label();
            screen.on_progress(format!(
                "Context compaction set to {label}; applies to the next provider request. Explicit agent max_history_bytes caps still apply."
            ));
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
        CommandInvocation, CommandOrigin, CommandPath, CommandRegistryBuilder, DIFF_COMMAND,
        MODEL_REFRESH_COMMAND, MODEL_SAVE_COMMAND, MODEL_SELECT_COMMAND, PROVIDER_ADD_COMMAND,
        ParsedArgument, RESUME_COMMAND, SUBAGENTS_COMMAND, YOLO_COMMAND, builtin_registry,
        test_registry,
    };
    use crate::ui::contract::UiEffect;
    use crate::ui::provider_setup::ProviderOption;
    use crate::ui::screen::Screen;
    use crate::ui::screen::test_api::ScreenTestExt;
    use crate::ui::transcript::{CementedItem, LiveContent};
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
        assert_eq!(screen.selection().agent(), "build");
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
        screen.set_input("/provider add".to_string());

        let effects = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(CommandId::new(PROVIDER_ADD_COMMAND).unwrap(), Vec::new()),
        )
        .expect("provider dispatch");

        assert!(effects.is_empty());
        assert!(matches!(
            screen.modals().overlay(),
            Some(crate::ui::overlay::OverlayState::ProviderSetup(_))
        ));
        assert!(screen.composer().text().is_empty());
    }

    /// `/resume` opens the async session picker and consumes the composer.
    /// The overlay itself arrives when the runtime reports the stored sessions;
    /// the dispatch only has to ask, atomically, and clear the command line.
    #[test]
    fn dispatch_resume_emits_the_picker_effect_and_consumes_the_command() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.set_input("/resume".to_string());

        let effects = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(CommandId::new(RESUME_COMMAND).unwrap(), Vec::new()),
        )
        .expect("resume dispatch");

        assert_eq!(effects, vec![UiEffect::OpenResumePicker]);
        assert!(screen.composer().text().is_empty());
    }

    #[test]
    fn dispatch_resume_rejects_arguments_atomically() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.set_input("/resume extra".to_string());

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
        assert_eq!(screen.composer().text(), "/resume extra");
    }

    #[test]
    fn dispatch_subagents_opens_the_existing_picker_without_an_effect() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.set_input("/subagents".to_string());

        let effects = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(CommandId::new(SUBAGENTS_COMMAND).unwrap(), Vec::new()),
        )
        .expect("subagents dispatch");

        assert!(effects.is_empty());
        assert!(matches!(
            screen.modals().overlay(),
            Some(crate::ui::overlay::OverlayState::SubagentPicker(_))
        ));
        assert!(screen.composer().text().is_empty());
    }

    #[test]
    fn dispatch_subagents_rejects_arguments_without_opening_the_picker() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.set_input("/subagents extra".to_string());

        assert!(matches!(
            dispatch(
                &registry,
                &mut screen,
                CommandInvocation::new(
                    CommandId::new(SUBAGENTS_COMMAND).unwrap(),
                    vec![ParsedArgument::Text("extra".to_string())],
                ),
            ),
            Err(DispatchError::InvalidInvocation(_))
        ));
        assert!(screen.modals().overlay().is_none());
        assert_eq!(screen.composer().text(), "/subagents extra");
    }

    /// `/diff` is a pure effect emission: clear the composer and ask the
    /// runtime to render the change blocks, with the optional path carried
    /// through to the effect.
    #[test]
    fn dispatch_diff_emits_the_diff_effect_with_and_without_a_path() {
        let registry = test_registry();

        let mut screen = Screen::new();
        screen.set_input("/diff".to_string());
        let effects = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(CommandId::new(DIFF_COMMAND).unwrap(), Vec::new()),
        )
        .expect("diff dispatch");
        assert_eq!(effects, vec![UiEffect::Diff { path: None }]);
        assert!(
            screen.composer().text().is_empty(),
            "the command line is consumed"
        );

        let mut screen = Screen::new();
        screen.set_input("/diff src/a.rs".to_string());
        let tracked = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(
                CommandId::new(DIFF_COMMAND).unwrap(),
                vec![ParsedArgument::Text("src/a.rs".to_string())],
            ),
        )
        .expect("path diff dispatch");
        assert_eq!(
            tracked,
            vec![UiEffect::Diff {
                path: Some("src/a.rs".to_string())
            }]
        );
    }

    #[test]
    fn dispatch_model_requests_switch_without_mutating_screen() {
        let theme_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root")
            .join("pluto-tui");
        let catalog = ThemeCatalog::load(theme_root);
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
                tool_support: pluto_engine::config::CapabilityEvidence::Supported,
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
                persist: true,
            }]
        );
        assert!(
            screen.selection().model().is_empty(),
            "the request is not an optimistic commit"
        );
        assert!(screen.composer().text().is_empty());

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
                persist: false,
            }]
        );
    }

    #[test]
    fn dispatch_model_refresh_clears_the_command_and_refreshes_all_providers() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.set_input("/model refresh".to_string());

        let effects = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(CommandId::new(MODEL_REFRESH_COMMAND).unwrap(), Vec::new()),
        )
        .expect("model refresh dispatch");

        assert_eq!(
            effects,
            vec![UiEffect::RefreshModels {
                scope: pluto_engine::models::RefreshScope::All,
                reason: pluto_engine::models::RefreshReason::Command,
            }]
        );
        assert!(screen.composer().text().is_empty());
    }

    #[test]
    fn unsupported_and_invalid_dispatches_are_atomic() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.set_input("/layout");
        let invalid =
            CommandInvocation::new(CommandId::new(super::LAYOUT_COMMAND).unwrap(), vec![]);
        assert!(matches!(
            dispatch(&registry, &mut screen, invalid),
            Err(DispatchError::InvalidInvocation(_))
        ));
        assert_eq!(screen.composer().text(), "/layout");

        let descriptor = CommandDescriptor::new(
            CommandId::new("plugin.acme.run").unwrap(),
            CommandPath::new(["run"]).unwrap(),
            "plugin command",
            ArgumentSchema::None,
            CommandOrigin::Plugin,
        )
        .unwrap();
        let plugin_registry = CommandRegistryBuilder::new()
            .command(descriptor)
            .build()
            .unwrap();
        let invocation = CommandInvocation::new(CommandId::new("plugin.acme.run").unwrap(), vec![]);
        screen.set_input("/run");
        assert!(matches!(
            dispatch(&plugin_registry, &mut screen, invocation),
            Err(DispatchError::UnsupportedOrigin(_))
        ));
        assert_eq!(screen.composer().text(), "/run");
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
        screen.start_session("session-id");
        screen
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(
                2,
                LiveContent::Echo("old conversation".to_string()),
            ));
        screen.set_input("/clear");

        let effects = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(CommandId::new(CLEAR_COMMAND).unwrap(), vec![]),
        )
        .unwrap();

        assert_eq!(effects, vec![UiEffect::ClearTranscript]);
        assert_eq!(
            screen.transcript().cemented().len(),
            1,
            "only the session header survives"
        );
        assert!(matches!(
            screen.transcript().cemented()[0].content,
            LiveContent::SessionHeader { .. }
        ));
        assert_eq!(
            screen.selection().model(),
            "opencode/deepseek-v4-flash-free",
            "the model is preserved"
        );
        assert!(
            screen.composer().text().is_empty(),
            "the command line is consumed"
        );
    }

    #[test]
    fn clear_dispatch_rejects_arguments_atomically() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.set_input("/clear extra");
        let invocation = CommandInvocation::new(
            CommandId::new(CLEAR_COMMAND).unwrap(),
            vec![ParsedArgument::Unsigned(7)],
        );
        assert!(matches!(
            dispatch(&registry, &mut screen, invocation),
            Err(DispatchError::InvalidInvocation(_))
        ));
        assert_eq!(screen.composer().text(), "/clear extra");
        assert!(screen.transcript().cemented().is_empty());
    }

    #[test]
    fn dispatch_yolo_enables_auto_approval_and_consumes_the_command() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.start_session("session-id");
        screen.set_input("/yolo");

        let effects = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(CommandId::new(YOLO_COMMAND).unwrap(), vec![]),
        )
        .unwrap();

        assert_eq!(effects, vec![UiEffect::SetAutoApprove(true)]);
        assert!(screen.auto_approve());
        assert!(screen.composer().text().is_empty());
        assert!(screen.transcript().cemented().iter().any(|item| {
            matches!(
                &item.content,
                crate::ui::transcript::LiveContent::SessionUpdate(message)
                    if message == "Automatic approvals enabled"
            )
        }));

        screen.set_input("/yolo");
        let effects = dispatch(
            &registry,
            &mut screen,
            CommandInvocation::new(CommandId::new(YOLO_COMMAND).unwrap(), vec![]),
        )
        .unwrap();

        assert_eq!(effects, vec![UiEffect::SetAutoApprove(false)]);
        assert!(!screen.auto_approve());
        assert!(screen.transcript().cemented().iter().any(|item| {
            matches!(
                &item.content,
                crate::ui::transcript::LiveContent::SessionUpdate(message)
                    if message == "Automatic approvals disabled"
            )
        }));
    }

    #[test]
    fn yolo_dispatch_rejects_arguments_atomically() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.set_input("/yolo extra");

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
        assert!(!screen.auto_approve());
        assert_eq!(screen.composer().text(), "/yolo extra");
    }
}
