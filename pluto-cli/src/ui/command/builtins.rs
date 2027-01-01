//! The built-in command table.
//!
//! Kept apart from `command.rs`, which holds the registry *types*: this is the
//! one place that lists what Pluto actually offers, and the two change for
//! unrelated reasons. Keeping them apart also makes the
//! conditional registrations below visible instead of buried mid-file.

use std::collections::BTreeMap;

use pluto_engine::config::ModelDescriptor;
use pluto_tui::theme::ThemeCatalog;

use crate::ui::agent_picker::AgentChoice;
use crate::ui::command::{
    ACTIVITY_COMMAND, AGENT_SELECT_COMMAND, ArgumentSchema, BACKGROUND_JOBS_COMMAND, CLEAR_COMMAND,
    COMPACT_COMMAND, CONTEXT_COMMAND, CommandDescriptor, CommandId, CommandOrigin, CommandPath,
    CommandRegistry, CommandRegistryBuilder, DIFF_COMMAND, EXPAND_COMMAND, EnumSchema, EnumValue,
    GroupDescriptor, GroupId, LAYOUT_COMMAND, MCP_COMMAND, MODEL_REFRESH_COMMAND,
    MODEL_SAVE_COMMAND, MODEL_SELECT_COMMAND, PERMISSIONS_COMMAND, PROVIDER_ADD_COMMAND,
    PaletteAffordance, PaletteGroup, PaletteRisk, QUIT_COMMAND, RESUME_COMMAND, RegistryError,
    STATUSLINE_COMMAND, SUBAGENTS_COMMAND, THEME_SELECT_COMMAND, YOLO_COMMAND,
};

/// Theme entries, dark group first.
///
/// `entries()` is slug-ordered, so light and dark palettes interleave in the
/// picker. Partition by variant instead of adding section headers the flat
/// palette list cannot render — the same "flat id list, grouped in place"
/// treatment models get below. `sort_by_key` is stable, so slug order survives
/// inside each group.
fn theme_values(catalog: &ThemeCatalog) -> Vec<EnumValue> {
    let mut entries = catalog.entries().collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.theme().is_light());
    entries
        .into_iter()
        .map(|entry| {
            let aliases: &[&str] = match entry.slug() {
                "kanagawa-wave" => &["dark"],
                "kanagawa-lotus" => &["light"],
                _ => &[],
            };
            // The suffix is what tells a reader where one group ends, since
            // `item_summary` renders `display()` and nothing else.
            let variant = if entry.theme().is_light() {
                "light"
            } else {
                "dark"
            };
            EnumValue::new(
                entry.slug(),
                format!("{} · {variant}", entry.display_name()),
                aliases.iter().copied(),
            )
        })
        .collect()
}

/// One entry per catalog id, keyed `provider/model`, so iteration is already
/// grouped by provider prefix — the "flat id list, grouped in place".
fn model_values(models: &BTreeMap<String, ModelDescriptor>) -> Vec<EnumValue> {
    models
        .iter()
        .filter(|(_, model)| model.is_agent_eligible())
        .map(|(id, _)| id.as_str())
        .map(EnumValue::plain)
        .collect()
}

fn provider_values(
    models: &BTreeMap<String, ModelDescriptor>,
    configured: &[String],
) -> Vec<EnumValue> {
    let mut names = configured
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    names.extend(models.values().map(|model| model.provider.clone()));
    names.into_iter().map(EnumValue::plain).collect()
}

/// Description as the display text, so `/agent ` reads as a menu rather than a
/// list of bare names.
fn agent_values(agents: &[AgentChoice]) -> Vec<EnumValue> {
    agents
        .iter()
        .map(|agent| {
            EnumValue::new(
                agent.name.as_str(),
                agent
                    .description
                    .clone()
                    .unwrap_or_else(|| agent.name.clone()),
                Vec::<&str>::new(),
            )
        })
        .collect()
}

fn labelled(values: &[(&str, &str)]) -> EnumSchema {
    EnumSchema::new(
        values
            .iter()
            .map(|(canonical, display)| EnumValue::new(*canonical, *display, Vec::<&str>::new())),
    )
}

pub fn builtin_registry(
    catalog: &ThemeCatalog,
    models: &BTreeMap<String, ModelDescriptor>,
    agents: &[AgentChoice],
) -> Result<CommandRegistry, RegistryError> {
    builtin_registry_with_providers(catalog, models, agents, &[])
}

pub fn builtin_registry_with_providers(
    catalog: &ThemeCatalog,
    models: &BTreeMap<String, ModelDescriptor>,
    agents: &[AgentChoice],
    configured_providers: &[String],
) -> Result<CommandRegistry, RegistryError> {
    let command = |id, path: &[&str], summary, schema| {
        CommandDescriptor::new(
            CommandId::new(id)?,
            CommandPath::new(path.iter().copied())?,
            summary,
            schema,
            CommandOrigin::BuiltIn,
        )
    };
    let grouped =
        |descriptor: CommandDescriptor, group: PaletteGroup| descriptor.with_palette_group(group);
    let configure = |descriptor| grouped(descriptor, PaletteGroup::Configure);
    let session = |descriptor| grouped(descriptor, PaletteGroup::Session);
    let safety = |descriptor| grouped(descriptor, PaletteGroup::Safety);
    let mut builder = CommandRegistryBuilder::new();

    let themes = theme_values(catalog);
    if !themes.is_empty() {
        builder.register_command(grouped(
            command(
                THEME_SELECT_COMMAND,
                &["theme"],
                "choose a theme",
                ArgumentSchema::Enum(EnumSchema::new(themes)),
            )?,
            PaletteGroup::Configure,
        ));
    }
    let model_values = model_values(models);
    builder.register_command(grouped(
        command(
            MODEL_SELECT_COMMAND,
            &["model"],
            "choose a model and save it as the default",
            ArgumentSchema::OptionalEnum(EnumSchema::new(model_values.clone())),
        )?,
        PaletteGroup::Configure,
    ));
    if !model_values.is_empty() {
        // Session-only scope is a separate command rather than a flag on the
        // first: the argument schema holds exactly one enum value, and
        // widening it to carry trailing flags would change parsing for every
        // command to give one of them an option. Two paths cost one
        // registration and keep the difference visible in the palette.
        builder.register_command(grouped(
            command(
                MODEL_SAVE_COMMAND,
                &["model", "save"],
                "choose a model for this session only",
                ArgumentSchema::Enum(EnumSchema::new(model_values.clone())),
            )?,
            PaletteGroup::Configure,
        ));
    }
    builder.register_command(grouped(
        command(
            MODEL_REFRESH_COMMAND,
            &["model", "refresh"],
            "refresh model catalogs",
            ArgumentSchema::OptionalEnum(EnumSchema::new(provider_values(
                models,
                configured_providers,
            ))),
        )?,
        PaletteGroup::Configure,
    ));
    let agents = agent_values(agents);
    if !agents.is_empty() {
        builder.register_command(grouped(
            command(
                AGENT_SELECT_COMMAND,
                &["agent"],
                "choose an agent",
                ArgumentSchema::Enum(EnumSchema::new(agents)),
            )?,
            PaletteGroup::Configure,
        ));
    }

    builder.register_group(
        GroupDescriptor::new(
            GroupId::new("pluto.provider")?,
            CommandPath::new(["provider"])?,
            "manage providers",
            CommandOrigin::BuiltIn,
        )?
        .with_palette_group(PaletteGroup::Configure),
    );

    for descriptor in [
        configure(
            command(
                PROVIDER_ADD_COMMAND,
                &["provider", "add"],
                "add a provider and store its credential",
                ArgumentSchema::None,
            )?
            .with_palette_affordance(PaletteAffordance::Open),
        ),
        configure(command(
            LAYOUT_COMMAND,
            &["layout"],
            "choose a layout",
            ArgumentSchema::Enum(labelled(&[
                ("zen", "distraction-free mode"),
                ("transcript", "full terminal chrome"),
            ])),
        )?),
        configure(
            command(
                STATUSLINE_COMMAND,
                &["statusline"],
                "show or hide status-line segments",
                ArgumentSchema::None,
            )?
            .with_palette_affordance(PaletteAffordance::Open),
        ),
        safety(
            command(
                YOLO_COMMAND,
                &["yolo"],
                "auto-approve host tool execution",
                ArgumentSchema::None,
            )?
            .with_palette_risk(PaletteRisk::ChangesHostExecutionPolicy),
        ),
        session(command(
            CONTEXT_COMMAND,
            &["context"],
            "show the latest request sizing and compaction pressure",
            ArgumentSchema::None,
        )?),
        session(command(
            MCP_COMMAND,
            &["mcp"],
            "show the MCP servers of this session",
            ArgumentSchema::None,
        )?),
        session(command(
            BACKGROUND_JOBS_COMMAND,
            &["bg"],
            "list and inspect background shell jobs",
            ArgumentSchema::None,
        )?),
        configure(command(
            ACTIVITY_COMMAND,
            &["activity"],
            "choose activity detail",
            ArgumentSchema::Enum(labelled(&[
                ("compact", "progressive activity receipts"),
                ("verbose", "full reasoning and tool calls"),
            ])),
        )?),
        configure(command(
            COMPACT_COMMAND,
            &["compact"],
            "choose conversation compaction",
            ArgumentSchema::Enum(EnumSchema::new([
                EnumValue::new(
                    "summarize",
                    "summarize older context into a checkpoint",
                    Vec::<&str>::new(),
                ),
                EnumValue::new("trim", "elide tool output and drop old messages", ["auto"]),
                EnumValue::new("off", "disable automatic compaction", Vec::<&str>::new()),
            ])),
        )?),
        configure(command(
            EXPAND_COMMAND,
            &["expand"],
            "expand tool output",
            ArgumentSchema::optional_unsigned(1, None),
        )?),
        session(
            command(
                RESUME_COMMAND,
                &["resume"],
                "resume a past session",
                ArgumentSchema::None,
            )?
            .with_palette_affordance(PaletteAffordance::Open),
        ),
        session(
            command(
                SUBAGENTS_COMMAND,
                &["subagents"],
                "list and open subagent conversations",
                ArgumentSchema::None,
            )?
            .with_palette_affordance(PaletteAffordance::Open),
        ),
        session(command(
            DIFF_COMMAND,
            &["diff"],
            "show this session's workspace changes",
            ArgumentSchema::OptionalText,
        )?),
        safety(
            command(
                PERMISSIONS_COMMAND,
                &["permissions"],
                "review and revoke saved approvals",
                ArgumentSchema::None,
            )?
            .with_palette_affordance(PaletteAffordance::Open),
        ),
        session(command(
            QUIT_COMMAND,
            &["quit"],
            "exit pluto",
            ArgumentSchema::None,
        )?),
        session(command(
            CLEAR_COMMAND,
            &["clear"],
            "clear the transcript",
            ArgumentSchema::None,
        )?),
    ] {
        builder.register_command(descriptor);
    }

    builder.build()
}
