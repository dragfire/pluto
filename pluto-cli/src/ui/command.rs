//! The runtime command domain.
//!
//! The registry is deliberately data-only. Parsing and completion borrow the
//! same process-lifetime snapshot. Prompt submission and built-in command
//! execution live in the crate-private controller/use-case layer.

pub(crate) mod dispatch;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use pluto_engine::config::ModelDescriptor;

use crate::ui::agent_picker::AgentChoice;
use pluto_tui::theme::ThemeCatalog;

pub const QUIT_COMMAND: &str = "pluto.ui.quit";
pub const CLEAR_COMMAND: &str = "pluto.ui.clear";
pub const EXPAND_COMMAND: &str = "pluto.ui.expand";
pub const LAYOUT_COMMAND: &str = "pluto.ui.layout";
pub const THEME_SELECT_COMMAND: &str = "pluto.theme.select";
pub const MODEL_SELECT_COMMAND: &str = "pluto.model.select";
/// Selects a model *and* writes it to `config.toml`. Distinct from
/// [`MODEL_SELECT_COMMAND`], which is session-scoped.
pub const MODEL_SAVE_COMMAND: &str = "pluto.model.save";
pub const AGENT_SELECT_COMMAND: &str = "pluto.agent.select";
pub const PROVIDER_ADD_COMMAND: &str = "pluto.provider.add";
pub const STATUSLINE_COMMAND: &str = "pluto.ui.statusline";
pub const RESUME_COMMAND: &str = "pluto.session.resume";
pub const PERMISSIONS_COMMAND: &str = "pluto.session.permissions";
pub const YOLO_COMMAND: &str = "pluto.ui.yolo";
pub const ACTIVITY_COMMAND: &str = "pluto.ui.activity";
pub const COMPACT_COMMAND: &str = "pluto.context.compact";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PluginId(Arc<str>);

impl PluginId {
    pub fn new(value: impl AsRef<str>) -> Result<Self, RegistryError> {
        let value = value.as_ref();
        if valid_segment(value) {
            Ok(Self(Arc::from(value)))
        } else {
            Err(RegistryError::InvalidPluginId(Arc::from(value)))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CommandId(Arc<str>);

impl CommandId {
    pub fn new(value: impl AsRef<str>) -> Result<Self, RegistryError> {
        let value = value.as_ref();
        if valid_dotted_identifier(value) {
            Ok(Self(Arc::from(value)))
        } else {
            Err(RegistryError::InvalidCommandId(Arc::from(value)))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GroupId(Arc<str>);

impl GroupId {
    pub fn new(value: impl AsRef<str>) -> Result<Self, RegistryError> {
        let value = value.as_ref();
        if valid_dotted_identifier(value) {
            Ok(Self(Arc::from(value)))
        } else {
            Err(RegistryError::InvalidGroupId(Arc::from(value)))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct CommandPath(Vec<Arc<str>>);

impl CommandPath {
    pub fn new<I, S>(segments: I) -> Result<Self, RegistryError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let segments = segments
            .into_iter()
            .map(|segment| {
                let segment = segment.as_ref();
                if valid_segment(segment) {
                    Ok(Arc::<str>::from(segment))
                } else {
                    Err(RegistryError::InvalidPathSegment(Arc::from(segment)))
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        if segments.is_empty() {
            return Err(RegistryError::EmptyPath);
        }
        Ok(Self(segments))
    }

    pub fn root() -> Self {
        Self::default()
    }

    pub fn segments(&self) -> impl DoubleEndedIterator<Item = &str> + ExactSizeIterator + '_ {
        self.0.iter().map(AsRef::as_ref)
    }

    pub fn segment_count(&self) -> usize {
        self.0.len()
    }

    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    pub fn segment(&self, index: usize) -> Option<&str> {
        self.0.get(index).map(AsRef::as_ref)
    }

    pub fn last_segment(&self) -> Option<&str> {
        self.0.last().map(AsRef::as_ref)
    }

    pub fn parent(&self) -> Option<CommandPath> {
        self.0
            .split_last()
            .map(|(_, parent)| CommandPath(parent.to_vec()))
    }

    pub fn display(&self) -> String {
        format!(
            "/{}",
            self.0
                .iter()
                .map(|s| s.as_ref())
                .collect::<Vec<_>>()
                .join(" ")
        )
    }

    pub(crate) fn starts_with(&self, prefix: &[&str]) -> bool {
        self.0.len() >= prefix.len()
            && self
                .0
                .iter()
                .zip(prefix)
                .all(|(left, right)| left.as_ref() == *right)
    }

    fn starts_with_path(&self, prefix: &CommandPath) -> bool {
        self.0.starts_with(&prefix.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumValue {
    canonical: Arc<str>,
    display: Arc<str>,
    aliases: Vec<Arc<str>>,
}

impl EnumValue {
    pub fn new(
        canonical: impl AsRef<str>,
        display: impl AsRef<str>,
        aliases: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<Self, RegistryError> {
        let canonical = canonical.as_ref();
        if !valid_segment(canonical) {
            return Err(RegistryError::InvalidEnumValue(Arc::from(canonical)));
        }
        let display = display.as_ref();
        if display.trim().is_empty() {
            return Err(RegistryError::InvalidEnumDisplay(Arc::from(display)));
        }
        let mut seen = HashSet::new();
        let aliases = aliases
            .into_iter()
            .map(|alias| {
                let alias = alias.as_ref();
                if !valid_segment(alias) {
                    return Err(RegistryError::InvalidAlias(Arc::from(alias)));
                }
                if alias == canonical || !seen.insert(alias.to_string()) {
                    return Err(RegistryError::AliasCollision(Arc::from(alias)));
                }
                Ok(Arc::<str>::from(alias))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            canonical: Arc::from(canonical),
            display: Arc::from(display),
            aliases,
        })
    }

    pub fn canonical(&self) -> &str {
        &self.canonical
    }
    pub fn display(&self) -> &str {
        &self.display
    }
    pub fn aliases(&self) -> &[Arc<str>] {
        &self.aliases
    }

    /// Build a catalog-model entry whose canonical is a `provider/model` id
    /// (e.g. `opencode/deepseek-v4-flash-free`).
    ///
    /// `EnumValue::new` uses [`valid_segment`], which rejects `/` because a
    /// slash is the path delimiter; a model id breaks that rule by design, so
    /// this constructor relaxes it. The read accessors are unchanged.
    ///
    /// Your job: construct the value with `canonical = id`, `display = id`, and
    /// no aliases — but keep the other validation rules from `valid_segment`
    /// (`!empty` and no whitespace), so a malformed catalog id still fails
    /// loudly at registry build time.
    pub fn model_id(id: impl AsRef<str>) -> Result<Self, RegistryError> {
        let id = id.as_ref();
        // The only difference from `valid_segment` is allowing `/` (the
        // `provider/model` delimiter); `!empty` and no-whitespace are retained.
        if id.is_empty() || id.chars().any(|c| c.is_whitespace()) {
            return Err(RegistryError::InvalidEnumValue(Arc::from(id)));
        }
        Ok(Self {
            canonical: Arc::from(id),
            display: Arc::from(id),
            aliases: Vec::new(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumSchema {
    values: Vec<EnumValue>,
}

impl EnumSchema {
    pub fn new(values: impl IntoIterator<Item = EnumValue>) -> Result<Self, RegistryError> {
        let values = values.into_iter().collect::<Vec<_>>();
        if values.is_empty() {
            return Err(RegistryError::EmptyEnum);
        }
        let mut names = HashSet::new();
        for value in &values {
            for name in
                std::iter::once(value.canonical()).chain(value.aliases().iter().map(AsRef::as_ref))
            {
                if !names.insert(name.to_string()) {
                    return Err(RegistryError::EnumValueCollision(Arc::from(name)));
                }
            }
        }
        Ok(Self { values })
    }

    pub fn values(&self) -> &[EnumValue] {
        &self.values
    }

    fn resolve(&self, value: &str) -> Option<&EnumValue> {
        self.values.iter().find(|entry| {
            entry.canonical() == value
                || entry.aliases().iter().any(|alias| alias.as_ref() == value)
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgumentSchema {
    None,
    Enum(EnumSchema),
    OptionalUnsigned { min: u64, max: Option<u64> },
}

impl ArgumentSchema {
    pub fn optional_unsigned(min: u64, max: Option<u64>) -> Result<Self, RegistryError> {
        if max.is_some_and(|max| max < min) {
            return Err(RegistryError::InvalidIntegerRange { min, max });
        }
        Ok(Self::OptionalUnsigned { min, max })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOrigin {
    BuiltIn,
    Plugin(PluginId),
    User,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandDescriptor {
    id: CommandId,
    path: CommandPath,
    summary: Arc<str>,
    schema: ArgumentSchema,
    origin: CommandOrigin,
}

impl CommandDescriptor {
    pub fn new(
        id: CommandId,
        path: CommandPath,
        summary: impl AsRef<str>,
        schema: ArgumentSchema,
        origin: CommandOrigin,
    ) -> Result<Self, RegistryError> {
        if summary.as_ref().trim().is_empty() {
            return Err(RegistryError::EmptySummary);
        }
        validate_origin(&id, &origin)?;
        Ok(Self {
            id,
            path,
            summary: Arc::from(summary.as_ref()),
            schema,
            origin,
        })
    }

    pub fn id(&self) -> &CommandId {
        &self.id
    }
    pub fn path(&self) -> &CommandPath {
        &self.path
    }
    pub fn summary(&self) -> &str {
        &self.summary
    }
    pub fn schema(&self) -> &ArgumentSchema {
        &self.schema
    }
    pub fn origin(&self) -> &CommandOrigin {
        &self.origin
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupDescriptor {
    id: GroupId,
    path: CommandPath,
    summary: Arc<str>,
    origin: CommandOrigin,
}

impl GroupDescriptor {
    pub fn new(
        id: GroupId,
        path: CommandPath,
        summary: impl AsRef<str>,
        origin: CommandOrigin,
    ) -> Result<Self, RegistryError> {
        if summary.as_ref().trim().is_empty() {
            return Err(RegistryError::EmptySummary);
        }
        validate_group_origin(&id, &origin)?;
        Ok(Self {
            id,
            path,
            summary: Arc::from(summary.as_ref()),
            origin,
        })
    }

    pub fn id(&self) -> &GroupId {
        &self.id
    }
    pub fn path(&self) -> &CommandPath {
        &self.path
    }
    pub fn summary(&self) -> &str {
        &self.summary
    }
    pub fn origin(&self) -> &CommandOrigin {
        &self.origin
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedArgument {
    Enum(Arc<str>),
    Unsigned(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandInvocation {
    command: CommandId,
    arguments: Vec<ParsedArgument>,
}

impl CommandInvocation {
    pub fn new(command: CommandId, arguments: Vec<ParsedArgument>) -> Self {
        Self { command, arguments }
    }
    pub fn command(&self) -> &CommandId {
        &self.command
    }
    pub fn arguments(&self) -> &[ParsedArgument] {
        &self.arguments
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionItem {
    Group(GroupId),
    Command(CommandId),
    ArgumentValue { command: CommandId, value: Arc<str> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryError {
    InvalidCommandId(Arc<str>),
    InvalidGroupId(Arc<str>),
    InvalidPluginId(Arc<str>),
    InvalidPathSegment(Arc<str>),
    EmptyPath,
    EmptySummary,
    InvalidEnumValue(Arc<str>),
    InvalidEnumDisplay(Arc<str>),
    InvalidAlias(Arc<str>),
    AliasCollision(Arc<str>),
    EnumValueCollision(Arc<str>),
    EmptyEnum,
    InvalidIntegerRange { min: u64, max: Option<u64> },
    DuplicateCommandId(CommandId),
    DuplicateGroupId(GroupId),
    DuplicatePath(CommandPath),
    PathCollision(CommandPath),
    InvalidOriginNamespace(Arc<str>),
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid command registry: {self:?}")
    }
}
impl std::error::Error for RegistryError {}

#[derive(Debug, Clone)]
pub struct CommandRegistry {
    commands: Vec<CommandDescriptor>,
    groups: Vec<GroupDescriptor>,
    by_id: HashMap<CommandId, usize>,
    by_group_id: HashMap<GroupId, usize>,
    by_path: HashMap<CommandPath, usize>,
}

#[derive(Debug, Default)]
pub struct CommandRegistryBuilder {
    commands: Vec<CommandDescriptor>,
    groups: Vec<GroupDescriptor>,
}

impl CommandRegistryBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn command(mut self, command: CommandDescriptor) -> Self {
        self.commands.push(command);
        self
    }

    pub fn register_command(&mut self, command: CommandDescriptor) {
        self.commands.push(command);
    }

    pub fn group(mut self, group: GroupDescriptor) -> Self {
        self.groups.push(group);
        self
    }

    pub fn register_group(&mut self, group: GroupDescriptor) {
        self.groups.push(group);
    }

    pub fn build(self) -> Result<CommandRegistry, RegistryError> {
        let mut registry = CommandRegistry {
            commands: self.commands,
            groups: self.groups,
            by_id: HashMap::new(),
            by_group_id: HashMap::new(),
            by_path: HashMap::new(),
        };
        for (index, command) in registry.commands.iter().enumerate() {
            if registry.by_id.insert(command.id.clone(), index).is_some() {
                return Err(RegistryError::DuplicateCommandId(command.id.clone()));
            }
            if registry
                .by_path
                .insert(command.path.clone(), index)
                .is_some()
            {
                return Err(RegistryError::DuplicatePath(command.path.clone()));
            }
        }
        for (index, group) in registry.groups.iter().enumerate() {
            if registry
                .by_group_id
                .insert(group.id.clone(), index)
                .is_some()
            {
                return Err(RegistryError::DuplicateGroupId(group.id.clone()));
            }
            if registry.by_path.contains_key(group.path()) {
                return Err(RegistryError::PathCollision(group.path().clone()));
            }
            // A command is allowed to be a prefix of another command path, but
            // a real group may not share a command's exact path.
            if registry.groups[..index]
                .iter()
                .any(|other| other.path() == group.path())
            {
                return Err(RegistryError::DuplicatePath(group.path().clone()));
            }
            registry
                .by_path
                .insert(group.path.clone(), usize::MAX - index);
        }
        Ok(registry)
    }
}

impl CommandRegistry {
    pub fn command(&self, id: &CommandId) -> Option<&CommandDescriptor> {
        self.by_id.get(id).map(|i| &self.commands[*i])
    }
    pub fn command_by_str(&self, id: &str) -> Option<&CommandDescriptor> {
        CommandId::new(id).ok().and_then(|id| self.command(&id))
    }
    pub fn group(&self, id: &GroupId) -> Option<&GroupDescriptor> {
        self.by_group_id.get(id).map(|i| &self.groups[*i])
    }
    pub fn commands(&self) -> &[CommandDescriptor] {
        &self.commands
    }
    pub fn groups(&self) -> &[GroupDescriptor] {
        &self.groups
    }

    pub fn command_at_path(&self, path: &[&str]) -> Option<&CommandDescriptor> {
        self.commands
            .iter()
            .find(|command| command.path.starts_with(path))
    }

    pub fn command_exact_at_path(&self, path: &[&str]) -> Option<&CommandDescriptor> {
        self.commands.iter().find(|command| {
            command.path().segment_count() == path.len() && command.path.starts_with(path)
        })
    }

    pub fn group_at_path(&self, path: &[&str]) -> Option<&GroupDescriptor> {
        self.groups
            .iter()
            .find(|group| group.path.starts_with(path))
    }

    pub fn completion(&self, path: &CommandPath, prefix: &str) -> Vec<CompletionItem> {
        let mut items = Vec::new();
        for group in &self.groups {
            if group.path().segment_count() == path.segment_count() + 1
                && group.path().starts_with_path(path)
                && group
                    .path()
                    .segment(path.segment_count())
                    .is_some_and(|segment| segment.starts_with(prefix))
            {
                items.push(CompletionItem::Group(group.id().clone()));
            }
        }
        for command in &self.commands {
            if command.path().segment_count() == path.segment_count() + 1
                && command.path().starts_with_path(path)
                && command
                    .path()
                    .segment(path.segment_count())
                    .is_some_and(|segment| segment.starts_with(prefix))
            {
                items.push(CompletionItem::Command(command.id().clone()));
            }
        }
        items
    }

    pub fn argument_values(&self, command: &CommandId, prefix: &str) -> Vec<CompletionItem> {
        let Some(descriptor) = self.command(command) else {
            return Vec::new();
        };
        let ArgumentSchema::Enum(schema) = descriptor.schema() else {
            return Vec::new();
        };
        schema
            .values()
            .iter()
            .filter(|value| value.canonical().starts_with(prefix))
            .map(|value| CompletionItem::ArgumentValue {
                command: command.clone(),
                value: Arc::from(value.canonical()),
            })
            .collect()
    }
}

pub fn builtin_registry(
    catalog: &ThemeCatalog,
    models: &BTreeMap<String, ModelDescriptor>,
    agents: &[AgentChoice],
) -> Result<CommandRegistry, RegistryError> {
    // `entries()` is slug-ordered, so light and dark palettes interleave in the
    // picker. Partition by variant instead of adding section headers the flat
    // palette list cannot render — the same "flat id list, grouped in place"
    // treatment models get below. `sort_by_key` is stable, so slug order
    // survives inside each group.
    let mut theme_entries = catalog.entries().collect::<Vec<_>>();
    theme_entries.sort_by_key(|entry| entry.theme().is_light());
    let theme_values = theme_entries
        .into_iter()
        .map(|entry| {
            let aliases = match entry.slug() {
                "kanagawa-wave" => vec!["dark"],
                "kanagawa-lotus" => vec!["light"],
                _ => Vec::new(),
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
                format!("{} · {}", entry.display_name(), variant),
                aliases,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    // One entry per catalog id, keyed `provider/model`, so iteration is already
    // grouped by provider prefix — the "flat id list, grouped in place".
    let model_values = models
        .keys()
        .map(EnumValue::model_id)
        .collect::<Result<Vec<_>, _>>()?;
    // Description as the display text, so `/agent ` reads as a menu rather than
    // a list of bare names.
    let agent_values = agents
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
        .collect::<Result<Vec<_>, _>>()?;
    let enum_values = |values: &[(&str, &str)]| {
        values
            .iter()
            .map(|(canonical, display)| EnumValue::new(*canonical, *display, Vec::<&str>::new()))
            .collect::<Result<Vec<_>, _>>()
            .and_then(EnumSchema::new)
    };
    let command = |id, path, summary, schema| {
        CommandDescriptor::new(
            CommandId::new(id)?,
            CommandPath::new(path)?,
            summary,
            schema,
            CommandOrigin::BuiltIn,
        )
    };
    let mut builder = CommandRegistryBuilder::new();
    if !theme_values.is_empty() {
        builder.register_command(command(
            THEME_SELECT_COMMAND,
            ["theme"],
            "choose a theme",
            ArgumentSchema::Enum(EnumSchema::new(theme_values)?),
        )?);
    }
    if !model_values.is_empty() {
        builder.register_command(command(
            MODEL_SELECT_COMMAND,
            ["model"],
            "choose a model for this session",
            ArgumentSchema::Enum(EnumSchema::new(model_values.clone())?),
        )?);
        // Saving is a separate command rather than a flag on the first: the
        // argument schema holds exactly one enum value, and widening it to
        // carry trailing flags would change parsing for every command to give
        // one of them an option. Two paths cost one registration and keep the
        // difference visible in the palette.
        // Built inline rather than through `command`: that closure's path
        // parameter is fixed to a one-segment array by its first use, and this
        // is the only two-segment built-in.
        builder.register_command(CommandDescriptor::new(
            CommandId::new(MODEL_SAVE_COMMAND)?,
            CommandPath::new(["model", "save"])?,
            "choose a model and write it to config.toml",
            ArgumentSchema::Enum(EnumSchema::new(model_values)?),
            CommandOrigin::BuiltIn,
        )?);
    }
    if !agent_values.is_empty() {
        builder.register_command(command(
            AGENT_SELECT_COMMAND,
            ["agent"],
            "choose an agent",
            ArgumentSchema::Enum(EnumSchema::new(agent_values)?),
        )?);
    }
    builder.register_group(GroupDescriptor::new(
        GroupId::new("pluto.provider")?,
        CommandPath::new(["provider"])?,
        "manage providers",
        CommandOrigin::BuiltIn,
    )?);
    builder.register_command(CommandDescriptor::new(
        CommandId::new(PROVIDER_ADD_COMMAND)?,
        CommandPath::new(["provider", "add"])?,
        "add a provider and store its credential",
        ArgumentSchema::None,
        CommandOrigin::BuiltIn,
    )?);
    builder
        .command(command(
            LAYOUT_COMMAND,
            ["layout"],
            "choose a layout",
            ArgumentSchema::Enum(enum_values(&[
                ("zen", "distraction-free mode"),
                ("transcript", "full terminal chrome"),
            ])?),
        )?)
        .command(command(
            STATUSLINE_COMMAND,
            ["statusline"],
            "show or hide status-line segments",
            ArgumentSchema::None,
        )?)
        .command(command(
            YOLO_COMMAND,
            ["yolo"],
            "auto-approve host tool execution",
            ArgumentSchema::None,
        )?)
        .command(command(
            ACTIVITY_COMMAND,
            ["activity"],
            "choose activity detail",
            ArgumentSchema::Enum(enum_values(&[
                ("compact", "progressive activity receipts"),
                ("verbose", "full reasoning and tool calls"),
            ])?),
        )?)
        .command(command(
            COMPACT_COMMAND,
            ["compact"],
            "choose conversation compaction",
            ArgumentSchema::Enum(enum_values(&[
                ("auto", "compact against the model-aware budget"),
                ("off", "send complete durable history"),
            ])?),
        )?)
        .command(command(
            EXPAND_COMMAND,
            ["expand"],
            "expand tool output",
            ArgumentSchema::optional_unsigned(1, None)?,
        )?)
        .command(command(
            RESUME_COMMAND,
            ["resume"],
            "resume a past session",
            ArgumentSchema::None,
        )?)
        .command(command(
            PERMISSIONS_COMMAND,
            ["permissions"],
            "review and revoke saved approvals",
            ArgumentSchema::None,
        )?)
        .command(command(
            QUIT_COMMAND,
            ["quit"],
            "exit pluto",
            ArgumentSchema::None,
        )?)
        .command(command(
            CLEAR_COMMAND,
            ["clear"],
            "clear the transcript",
            ArgumentSchema::None,
        )?)
        .build()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandParseError {
    EmptyCommand,
    MalformedPath,
    UnknownCommand(String),
    MissingArgument(CommandId),
    InvalidArgument(String),
    ExtraArguments,
    IntegerOverflow,
}
impl fmt::Display for CommandParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for CommandParseError {}

pub fn parse(
    registry: &CommandRegistry,
    input: &str,
) -> Result<CommandInvocation, CommandParseError> {
    if !input.starts_with('/') {
        return Err(CommandParseError::MalformedPath);
    }
    let tokens = input[1..].split_whitespace().collect::<Vec<_>>();
    if tokens.is_empty() {
        return Err(CommandParseError::EmptyCommand);
    }
    let mut selected = None;
    for length in (1..=tokens.len()).rev() {
        let path = &tokens[..length];
        if let Some(command) = registry.command_exact_at_path(path) {
            selected = Some((command, length));
            break;
        }
    }
    let Some((command, consumed)) = selected else {
        return Err(CommandParseError::UnknownCommand(tokens.join(" ")));
    };
    // `/` is legal in an enum argument (a `provider/model` id), so it is only
    // rejected here — inside the matched command's path — never in the trailing
    // argument. Registered paths cannot contain `/` by construction, so this
    // guard is mostly documentary; without the old blanket check, an argument
    // like `opencode/deepseek-v4-flash-free` parses and resolves normally.
    if tokens[..consumed].iter().any(|token| token.contains('/')) {
        return Err(CommandParseError::MalformedPath);
    }
    let args = &tokens[consumed..];
    let arguments = match command.schema() {
        ArgumentSchema::None => {
            if args.is_empty() {
                Vec::new()
            } else {
                return Err(CommandParseError::ExtraArguments);
            }
        }
        ArgumentSchema::Enum(schema) => {
            let Some(value) = args.first() else {
                return Err(CommandParseError::MissingArgument(command.id().clone()));
            };
            if args.len() > 1 {
                return Err(CommandParseError::ExtraArguments);
            }
            let Some(value) = schema.resolve(value) else {
                return Err(CommandParseError::InvalidArgument((*value).to_string()));
            };
            vec![ParsedArgument::Enum(Arc::from(value.canonical()))]
        }
        ArgumentSchema::OptionalUnsigned { min, max } => {
            if args.is_empty() {
                Vec::new()
            } else {
                if args.len() > 1 {
                    return Err(CommandParseError::ExtraArguments);
                }
                let value = args[0].parse::<u64>().map_err(|error| {
                    if error.kind() == &std::num::IntErrorKind::PosOverflow {
                        CommandParseError::IntegerOverflow
                    } else {
                        CommandParseError::InvalidArgument(args[0].to_string())
                    }
                })?;
                if value < *min || max.is_some_and(|max| value > max) {
                    return Err(CommandParseError::InvalidArgument(value.to_string()));
                }
                vec![ParsedArgument::Unsigned(value)]
            }
        }
    };
    Ok(CommandInvocation::new(command.id().clone(), arguments))
}

fn valid_segment(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|c| c != '/' && !c.is_whitespace())
}
fn valid_dotted_identifier(value: &str) -> bool {
    value.split('.').count() >= 2 && value.split('.').all(valid_identifier_segment)
}
fn valid_identifier_segment(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn validate_origin(id: &CommandId, origin: &CommandOrigin) -> Result<(), RegistryError> {
    let valid = match origin {
        CommandOrigin::BuiltIn => id.as_str().starts_with("pluto."),
        CommandOrigin::Plugin(plugin) => id
            .as_str()
            .starts_with(&format!("plugin.{}.", plugin.as_str())),
        CommandOrigin::User => id.as_str().starts_with("user."),
    };
    valid
        .then_some(())
        .ok_or_else(|| RegistryError::InvalidOriginNamespace(Arc::from(id.as_str())))
}
fn validate_group_origin(id: &GroupId, origin: &CommandOrigin) -> Result<(), RegistryError> {
    let valid = match origin {
        CommandOrigin::BuiltIn => id.as_str().starts_with("pluto."),
        CommandOrigin::Plugin(plugin) => id
            .as_str()
            .starts_with(&format!("plugin.{}.", plugin.as_str())),
        CommandOrigin::User => id.as_str().starts_with("user."),
    };
    valid
        .then_some(())
        .ok_or_else(|| RegistryError::InvalidOriginNamespace(Arc::from(id.as_str())))
}

#[cfg(test)]
pub fn test_registry() -> Arc<CommandRegistry> {
    Arc::new(
        builtin_registry(
            &ThemeCatalog::load(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .expect("workspace root"),
            ),
            // Models stay empty because an install with no `[models]` is a
            // real state. Agents do not: the two built-ins always exist, so a
            // fixture without them would test a palette production never has.
            &BTreeMap::new(),
            &crate::ui::bench::bench_agents(),
        )
        .expect("test registry"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(id: &str, path: &[&str], schema: ArgumentSchema) -> CommandDescriptor {
        CommandDescriptor::new(
            CommandId::new(id).unwrap(),
            CommandPath::new(path.iter().copied()).unwrap(),
            "test command",
            schema,
            CommandOrigin::BuiltIn,
        )
        .unwrap()
    }

    fn group(id: &str, path: &[&str]) -> GroupDescriptor {
        GroupDescriptor::new(
            GroupId::new(id).unwrap(),
            CommandPath::new(path.iter().copied()).unwrap(),
            "test group",
            CommandOrigin::BuiltIn,
        )
        .unwrap()
    }

    fn completion_registry() -> CommandRegistry {
        CommandRegistryBuilder::new()
            .group(group("pluto.test.group.alpha", &["alpha"]))
            .group(group("pluto.test.group.admin", &["admin"]))
            .group(group("pluto.test.group.tools", &["admin", "tools"]))
            .group(group(
                "pluto.test.group.internal",
                &["admin", "tools", "internal"],
            ))
            .command(descriptor(
                "pluto.test.command.beta",
                &["beta"],
                ArgumentSchema::None,
            ))
            .command(descriptor(
                "pluto.test.command.add",
                &["admin", "add"],
                ArgumentSchema::None,
            ))
            .command(descriptor(
                "pluto.test.command.deep",
                &["admin", "tools", "deep"],
                ArgumentSchema::None,
            ))
            .build()
            .unwrap()
    }

    #[test]
    fn command_path_iterates_in_order_with_exact_length() {
        let path = CommandPath::new(["one", "two", "three"]).unwrap();
        let segments = path.segments();

        assert_eq!(segments.len(), 3);
        assert_eq!(segments.collect::<Vec<_>>(), ["one", "two", "three"]);
    }

    #[test]
    fn root_path_has_no_segments() {
        let root = CommandPath::root();

        assert!(root.is_root());
        assert_eq!(root.segment_count(), 0);
        assert_eq!(root.segments().len(), 0);
        assert_eq!(root.segments().next(), None);
    }

    #[test]
    fn command_path_supports_indexed_and_last_segment_access() {
        let path = CommandPath::new(["one", "two", "three"]).unwrap();

        assert_eq!(path.segment(0), Some("one"));
        assert_eq!(path.segment(1), Some("two"));
        assert_eq!(path.segment(2), Some("three"));
        assert_eq!(path.segment(3), None);
        assert_eq!(path.last_segment(), Some("three"));
        assert_eq!(CommandPath::root().last_segment(), None);
    }

    #[test]
    fn command_path_parent_handles_root_single_and_multiple_segments() {
        assert_eq!(CommandPath::root().parent(), None);
        assert_eq!(
            CommandPath::new(["one"]).unwrap().parent(),
            Some(CommandPath::root())
        );

        let original = CommandPath::new(["one", "two", "three"]).unwrap();
        assert_eq!(
            original.parent(),
            Some(CommandPath::new(["one", "two"]).unwrap())
        );
        assert_eq!(
            original.segments().collect::<Vec<_>>(),
            ["one", "two", "three"]
        );
    }

    #[test]
    fn completion_filters_immediate_children_and_preserves_order() {
        let registry = completion_registry();

        assert_eq!(
            registry.completion(&CommandPath::root(), ""),
            vec![
                CompletionItem::Group(GroupId::new("pluto.test.group.alpha").unwrap()),
                CompletionItem::Group(GroupId::new("pluto.test.group.admin").unwrap()),
                CompletionItem::Command(CommandId::new("pluto.test.command.beta").unwrap()),
            ]
        );
        assert_eq!(
            registry.completion(&CommandPath::new(["admin"]).unwrap(), ""),
            vec![
                CompletionItem::Group(GroupId::new("pluto.test.group.tools").unwrap()),
                CompletionItem::Command(CommandId::new("pluto.test.command.add").unwrap()),
            ]
        );
        assert_eq!(
            registry.completion(&CommandPath::root(), "al"),
            vec![CompletionItem::Group(
                GroupId::new("pluto.test.group.alpha").unwrap()
            )]
        );
        assert_eq!(
            registry.completion(&CommandPath::new(["admin", "tools"]).unwrap(), ""),
            vec![
                CompletionItem::Group(GroupId::new("pluto.test.group.internal").unwrap()),
                CompletionItem::Command(CommandId::new("pluto.test.command.deep").unwrap()),
            ]
        );
    }

    #[test]
    fn builtins_are_catalog_backed_and_deterministic() {
        let registry = test_registry();
        assert_eq!(registry.commands().len(), 13);
        assert_eq!(registry.commands()[0].path().display(), "/theme");
        let theme = registry.command_by_str(THEME_SELECT_COMMAND).unwrap();
        let ArgumentSchema::Enum(values) = theme.schema() else {
            panic!("theme schema")
        };
        assert!(
            values
                .values()
                .iter()
                .any(|value| value.canonical() == "kanagawa-wave")
        );
        assert_eq!(
            values
                .values()
                .iter()
                .filter(|value| value.canonical() == "kanagawa-wave")
                .count(),
            1
        );
        assert_eq!(
            values
                .values()
                .iter()
                .find(|value| value.canonical() == "kanagawa-wave")
                .unwrap()
                .aliases()[0]
                .as_ref(),
            "dark"
        );
        let yolo = parse(&registry, "/yolo").unwrap();
        assert_eq!(yolo.command().as_str(), YOLO_COMMAND);
        assert!(yolo.arguments().is_empty());
    }

    /// The catalog feeds one `/model` entry per provider/model id, and `parse`
    /// accepts the `/`-bearing id as a normal enum argument. Pins both the "flat
    /// id list, grouped in place" presentation and the relaxed path rule.
    #[test]
    fn model_command_builds_from_catalog_and_parses_provider_qualified_ids() {
        let mut models = std::collections::BTreeMap::new();
        models.insert(
            "opencode/deepseek-v4-flash-free".to_string(),
            ModelDescriptor {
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
        models.insert(
            "openrouter/ling-tiny-free".to_string(),
            ModelDescriptor {
                id: "openrouter/ling-tiny-free".to_string(),
                provider: "openrouter".to_string(),
                wire_model: "inclusionai/ling-3.0-tiny:free".to_string(),
                display_name: None,
                capabilities: Vec::new(),
                support_efforts: Vec::new(),
                max_context_size: Some(262_144),
                max_output_size: None,
                reasoning_key: None,
                ..Default::default()
            },
        );
        let catalog = ThemeCatalog::load(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .expect("workspace root"),
        );
        let registry = builtin_registry(&catalog, &models, &[]).unwrap();

        // Models appear in catalog order (already `provider/model`-sorted), so
        // same-provider ids are adjacent instead of interleaved.
        let command = registry.command_by_str(MODEL_SELECT_COMMAND).unwrap();
        let ArgumentSchema::Enum(schema) = command.schema() else {
            panic!("model command must be an enum");
        };
        let ids: Vec<&str> = schema.values().iter().map(|v| v.canonical()).collect();
        assert_eq!(
            ids,
            [
                "opencode/deepseek-v4-flash-free",
                "openrouter/ling-tiny-free"
            ]
        );

        // The provider/model id is a legal argument now that `/` is only
        // rejected inside the command path.
        let invocation = parse(&registry, "/model openrouter/ling-tiny-free").unwrap();
        assert_eq!(
            invocation.arguments(),
            &[ParsedArgument::Enum(Arc::from("openrouter/ling-tiny-free"))]
        );
    }

    /// A slash in the command *path* (not an argument) is still malformed.
    #[test]
    fn parser_still_rejects_slash_in_a_path_position() {
        let registry = test_registry();
        assert!(matches!(
            parse(&registry, "/theme/dark"),
            Err(CommandParseError::UnknownCommand(_))
        ));
    }

    #[test]
    fn validates_identifiers_paths_ranges_and_values() {
        assert!(CommandId::new("pluto").is_err());
        assert!(CommandId::new("Pluto.ui").is_err());
        assert!(CommandPath::new(["two words"]).is_err());
        assert!(CommandPath::new(["a/b"]).is_err());
        assert!(ArgumentSchema::optional_unsigned(4, Some(3)).is_err());
        assert!(EnumValue::new("bad/value", "Bad", Vec::<&str>::new()).is_err());
        assert!(EnumValue::new("ok", "", Vec::<&str>::new()).is_err());
        let duplicate = EnumSchema::new([
            EnumValue::new("one", "One", ["alias"]).unwrap(),
            EnumValue::new("two", "Two", ["alias"]).unwrap(),
        ]);
        assert!(duplicate.is_err());
    }

    #[test]
    fn validates_duplicates_collisions_and_namespaces() {
        let command = descriptor("pluto.test.one", &["one"], ArgumentSchema::None);
        let duplicate_id = descriptor("pluto.test.one", &["two"], ArgumentSchema::None);
        assert!(matches!(
            CommandRegistryBuilder::new()
                .command(command.clone())
                .command(duplicate_id)
                .build(),
            Err(RegistryError::DuplicateCommandId(_))
        ));
        let duplicate_path = descriptor("pluto.test.two", &["one"], ArgumentSchema::None);
        assert!(matches!(
            CommandRegistryBuilder::new()
                .command(command.clone())
                .command(duplicate_path)
                .build(),
            Err(RegistryError::DuplicatePath(_))
        ));
        let group = GroupDescriptor::new(
            GroupId::new("pluto.test.group").unwrap(),
            CommandPath::new(["one"]).unwrap(),
            "group",
            CommandOrigin::BuiltIn,
        )
        .unwrap();
        assert!(matches!(
            CommandRegistryBuilder::new()
                .command(command)
                .group(group)
                .build(),
            Err(RegistryError::PathCollision(_))
        ));
        assert!(
            CommandDescriptor::new(
                CommandId::new("user.command").unwrap(),
                CommandPath::new(["user"]).unwrap(),
                "bad",
                ArgumentSchema::None,
                CommandOrigin::BuiltIn
            )
            .is_err()
        );
        let plugin = PluginId::new("acme").unwrap();
        assert!(
            CommandDescriptor::new(
                CommandId::new("plugin.other.command").unwrap(),
                CommandPath::new(["other"]).unwrap(),
                "bad",
                ArgumentSchema::None,
                CommandOrigin::Plugin(plugin)
            )
            .is_err()
        );
    }

    #[test]
    fn parser_uses_longest_path_and_canonicalizes_aliases() {
        let registry = CommandRegistryBuilder::new()
            .command(descriptor(
                "pluto.test.short",
                &["foo"],
                ArgumentSchema::None,
            ))
            .command(descriptor(
                "pluto.test.long",
                &["foo", "bar"],
                ArgumentSchema::None,
            ))
            .build()
            .unwrap();
        let invocation = parse(&registry, "/foo bar").unwrap();
        assert_eq!(invocation.command().as_str(), "pluto.test.long");

        let registry = test_registry();
        let invocation = parse(&registry, "/theme\tdark").unwrap();
        assert_eq!(
            invocation.arguments(),
            &[ParsedArgument::Enum(Arc::from("kanagawa-wave"))]
        );
        assert!(matches!(
            parse(&registry, " /quit"),
            Err(CommandParseError::MalformedPath)
        ));
    }

    #[test]
    fn parser_reports_schema_errors_without_prompt_fallback() {
        let registry = test_registry();
        assert!(matches!(
            parse(&registry, "/"),
            Err(CommandParseError::EmptyCommand)
        ));
        assert!(matches!(
            parse(&registry, "/missing"),
            Err(CommandParseError::UnknownCommand(_))
        ));
        assert!(matches!(
            parse(&registry, "/theme"),
            Err(CommandParseError::MissingArgument(_))
        ));
        assert!(matches!(
            parse(&registry, "/theme unknown"),
            Err(CommandParseError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse(&registry, "/quit extra"),
            Err(CommandParseError::ExtraArguments)
        ));
        assert!(matches!(
            parse(&registry, "/expand 0"),
            Err(CommandParseError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse(&registry, "/expand 18446744073709551616"),
            Err(CommandParseError::IntegerOverflow)
        ));
        assert!(matches!(
            parse(&registry, "/expand 9"),
            Ok(CommandInvocation { .. })
        ));
    }

    #[test]
    fn clear_parses_without_arguments_like_quit() {
        let registry = test_registry();
        assert!(registry.command_by_str(CLEAR_COMMAND).is_some());
        let invocation = parse(&registry, "/clear").unwrap();
        assert_eq!(invocation.command().as_str(), CLEAR_COMMAND);
        assert!(invocation.arguments().is_empty());
        assert!(matches!(
            parse(&registry, "/clear extra"),
            Err(CommandParseError::ExtraArguments)
        ));
    }
}
