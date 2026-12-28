//! The runtime command domain.
//!
//! The registry is deliberately data-only. Parsing and completion borrow the
//! same process-lifetime snapshot. Prompt submission and built-in command
//! execution live in the crate-private controller/use-case layer.

pub(crate) mod availability;
pub(crate) mod builtins;
pub(crate) mod dispatch;

pub use builtins::{builtin_registry, builtin_registry_with_providers};

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

pub const QUIT_COMMAND: &str = "pluto.ui.quit";
pub const CLEAR_COMMAND: &str = "pluto.ui.clear";
pub const EXPAND_COMMAND: &str = "pluto.ui.expand";
pub const LAYOUT_COMMAND: &str = "pluto.ui.layout";
pub const THEME_SELECT_COMMAND: &str = "pluto.theme.select";
/// Selects a model and persists it as `config.toml`'s `default_model`.
pub const MODEL_SELECT_COMMAND: &str = "pluto.model.select";
/// Selects a model for this session only, leaving `config.toml` untouched.
/// The second registered path for `/model save`; distinct from
/// [`MODEL_SELECT_COMMAND`], which persists.
pub const MODEL_SAVE_COMMAND: &str = "pluto.model.save";
/// Force a provider catalog refresh. The optional argument is a configured
/// provider name; no argument refreshes every configured endpoint.
pub const MODEL_REFRESH_COMMAND: &str = "pluto.model.refresh";
pub const AGENT_SELECT_COMMAND: &str = "pluto.agent.select";
pub const PROVIDER_ADD_COMMAND: &str = "pluto.provider.add";
pub const STATUSLINE_COMMAND: &str = "pluto.ui.statusline";
pub const RESUME_COMMAND: &str = "pluto.session.resume";
pub const SUBAGENTS_COMMAND: &str = "pluto.session.subagents";
pub const PERMISSIONS_COMMAND: &str = "pluto.session.permissions";
pub const BACKGROUND_JOBS_COMMAND: &str = "pluto.session.background_jobs";
pub const YOLO_COMMAND: &str = "pluto.ui.yolo";
pub const ACTIVITY_COMMAND: &str = "pluto.ui.activity";
pub const COMPACT_COMMAND: &str = "pluto.context.compact";
/// Displays the most recent engine-owned request-sizing snapshot.
pub const CONTEXT_COMMAND: &str = "pluto.context.show";
/// Show this session's cumulative workspace changes. The optional argument is
/// a single path to narrow the report to.
pub const DIFF_COMMAND: &str = "pluto.session.diff";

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

/// The stable display sections of the root palette.
///
/// This is deliberately separate from [`GroupId`]. Registry groups describe
/// slash-command paths such as `/provider`; these values describe where a
/// top-level entry belongs when it is shown to a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaletteGroup {
    Session,
    Configure,
    Safety,
}

impl PaletteGroup {
    /// The order is part of the palette vocabulary. New commands join one of
    /// these sections; adding one does not move the sections around.
    pub const ALL: [Self; 3] = [Self::Session, Self::Configure, Self::Safety];

    pub const fn order(self) -> usize {
        match self {
            Self::Session => 0,
            Self::Configure => 1,
            Self::Safety => 2,
        }
    }
}

/// What Enter does with a palette command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteAffordance {
    Execute,
    Open,
}

/// A command that changes host-execution policy is called out in the palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteRisk {
    None,
    ChangesHostExecutionPolicy,
}

/// Why a command is not immediately available in the current turn.
///
/// These are domain reasons, not display strings. The palette view owns the
/// wording so availability classification cannot accidentally depend on its
/// current visual vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvailabilityReason {
    AgentSwitchWaitsForTurn,
    TurnInProgress,
    CancellationInProgress,
}

/// The three states a palette command can have while the screen changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandAvailability {
    Available,
    Deferred(AvailabilityReason),
    Refused(AvailabilityReason),
}

/// One selectable value of an enum argument, with the text the palette shows
/// for it and any aliases that also resolve to it.
///
/// Plain data. The previous version validated the canonical against
/// [`valid_segment`], the display against emptiness, and the aliases against
/// each other, which forced a `model_id` constructor whose only purpose was to
/// opt a `provider/model` id back out of the slash rule it broke by design.
/// Every value here is either a literal written a few lines below or an id the
/// catalog already accepted, so the validation rejected nothing that reached it
/// — and rejecting *anything* discarded the entire registry, taking thirteen
/// working commands down with one bad catalog row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumValue {
    canonical: Arc<str>,
    display: Arc<str>,
    aliases: Vec<Arc<str>>,
}

impl EnumValue {
    pub fn new(
        canonical: impl Into<Arc<str>>,
        display: impl Into<Arc<str>>,
        aliases: impl IntoIterator<Item = impl Into<Arc<str>>>,
    ) -> Self {
        Self {
            canonical: canonical.into(),
            display: display.into(),
            aliases: aliases.into_iter().map(Into::into).collect(),
        }
    }

    /// A value whose canonical text is also what the palette shows.
    pub fn plain(canonical: impl Into<Arc<str>> + Clone) -> Self {
        Self::new(canonical.clone(), canonical, Vec::<Arc<str>>::new())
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
}

/// The values of one enum argument, in palette order.
///
/// A newtype rather than a bare slice so `values` and `resolve` stay together,
/// and because `ArgumentSchema::Enum(schema)` is matched by name in the parser
/// and the palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumSchema {
    values: Vec<EnumValue>,
}

impl EnumSchema {
    pub fn new(values: impl IntoIterator<Item = EnumValue>) -> Self {
        Self {
            values: values.into_iter().collect(),
        }
    }

    pub fn values(&self) -> &[EnumValue] {
        &self.values
    }

    /// The entry `value` names, by canonical or by alias.
    fn resolve(&self, value: &str) -> Option<&EnumValue> {
        self.values.iter().find(|entry| {
            entry.canonical() == value
                || entry.aliases().iter().any(|alias| alias.as_ref() == value)
        })
    }

    pub(crate) fn canonical(&self, value: &str) -> Option<&str> {
        self.resolve(value).map(EnumValue::canonical)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgumentSchema {
    None,
    Enum(EnumSchema),
    OptionalEnum(EnumSchema),
    OptionalUnsigned {
        min: u64,
        max: Option<u64>,
    },
    /// At most one free-text argument, kept whole (a path may contain a slash,
    /// which `split_whitespace` preserves inside a single token).
    OptionalText,
}

impl ArgumentSchema {
    /// A range written at a call site below. An inverted one is a compile-time
    /// typo, not a runtime condition, so this does not report it — the parser
    /// simply matches nothing, and the single caller passes `(1, None)`.
    pub fn optional_unsigned(min: u64, max: Option<u64>) -> Self {
        Self::OptionalUnsigned { min, max }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOrigin {
    BuiltIn,
    /// Never produced by `builtin_registry`; only the benchmarks construct one,
    /// to measure a registry larger than the sixteen built-ins.
    Plugin,
    /// Reserved. **Nothing constructs this**, and no loader exists — there is no
    /// directory scan, config key, or path that turns a user-authored file into
    /// a command, and `dispatch` refuses any origin but `BuiltIn` before it
    /// looks at the arguments.
    ///
    /// Kept as the name the feature would take, not as evidence that it is
    /// half-built. Custom *agents* are the extension point that does exist
    /// (`pluto_engine::agent::catalog`); if commands follow, that module is the
    /// shape to copy — a real scan, typed errors for unknown names, and
    /// per-item failures collected so one bad definition cannot discard the
    /// rest.
    User,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandDescriptor {
    id: CommandId,
    path: CommandPath,
    summary: Arc<str>,
    schema: ArgumentSchema,
    origin: CommandOrigin,
    palette_group: PaletteGroup,
    palette_affordance: PaletteAffordance,
    palette_risk: PaletteRisk,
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
        Ok(Self {
            id,
            path,
            summary: Arc::from(summary.as_ref()),
            schema,
            origin,
            palette_group: PaletteGroup::Configure,
            palette_affordance: PaletteAffordance::Execute,
            palette_risk: PaletteRisk::None,
        })
    }

    pub fn with_palette_group(mut self, group: PaletteGroup) -> Self {
        self.palette_group = group;
        self
    }

    pub fn with_palette_affordance(mut self, affordance: PaletteAffordance) -> Self {
        self.palette_affordance = affordance;
        self
    }

    pub fn with_palette_risk(mut self, risk: PaletteRisk) -> Self {
        self.palette_risk = risk;
        self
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
    pub fn palette_group(&self) -> PaletteGroup {
        self.palette_group
    }
    pub fn palette_affordance(&self) -> PaletteAffordance {
        if matches!(
            &self.schema,
            ArgumentSchema::Enum(_) | ArgumentSchema::OptionalEnum(_)
        ) {
            PaletteAffordance::Open
        } else {
            self.palette_affordance
        }
    }
    pub fn palette_risk(&self) -> PaletteRisk {
        self.palette_risk
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupDescriptor {
    id: GroupId,
    path: CommandPath,
    summary: Arc<str>,
    origin: CommandOrigin,
    palette_group: PaletteGroup,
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
        Ok(Self {
            id,
            path,
            summary: Arc::from(summary.as_ref()),
            origin,
            palette_group: PaletteGroup::Configure,
        })
    }

    pub fn with_palette_group(mut self, group: PaletteGroup) -> Self {
        self.palette_group = group;
        self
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
    pub fn palette_group(&self) -> PaletteGroup {
        self.palette_group
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedArgument {
    Enum(Arc<str>),
    Unsigned(u64),
    Text(String),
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
    InvalidPathSegment(Arc<str>),
    EmptyPath,
    EmptySummary,
    DuplicateCommandId(CommandId),
    DuplicateGroupId(GroupId),
    DuplicatePath(CommandPath),
    PathCollision(CommandPath),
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
}

/// What already claimed a path, so `build` can name the right collision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathOwner {
    Command,
    Group,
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
        };
        // Local, not a field. This was retained on the registry for the process
        // lifetime under a name that reads as a lookup index, but nothing ever
        // looked anything up in it — `command_exact_at_path` scans, and the
        // group entries were stored as `usize::MAX - index`, a sentinel no
        // reader ever decoded. It is a set of claimed paths, used once, here.
        let mut claimed: HashMap<CommandPath, PathOwner> = HashMap::new();
        for (index, command) in registry.commands.iter().enumerate() {
            if registry.by_id.insert(command.id.clone(), index).is_some() {
                return Err(RegistryError::DuplicateCommandId(command.id.clone()));
            }
            if claimed
                .insert(command.path.clone(), PathOwner::Command)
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
            // A command may be a *prefix* of another command's path, but a group
            // may not sit on a path something else already claimed. Which error
            // is reported depends on what claimed it first, so the two cases
            // stay distinguishable to a reader of the failure.
            match claimed.insert(group.path.clone(), PathOwner::Group) {
                Some(PathOwner::Command) => {
                    return Err(RegistryError::PathCollision(group.path().clone()));
                }
                Some(PathOwner::Group) => {
                    return Err(RegistryError::DuplicatePath(group.path().clone()));
                }
                None => {}
            }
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

    /// Deliberately a scan, not a map lookup.
    ///
    /// `CommandPath` owns `Vec<Arc<str>>`, so querying a `HashMap` keyed by it
    /// from a `&[&str]` means building one first — an allocation per lookup,
    /// against a real registry of fifteen commands where the `segment_count`
    /// test rejects almost every candidate before comparing a byte. The
    /// `command/completion-scaling/path-lookup` benchmark reaches a thousand
    /// commands, but only a synthetic plugin registry gets there, and plugins
    /// are not a feature. Index this when something actually registers at that
    /// scale, and measure the allocation before believing it is faster.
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

    /// Palette-only command discovery in stable display order. The shipped
    /// completion contract is intentionally left in [`Self::completion`]; this
    /// matcher is opt-in at the screen boundary so Tab completion and every
    /// flag-off palette keep their existing prefix behavior.
    pub fn palette_completion(&self, path: &CommandPath, prefix: &str) -> Vec<CompletionItem> {
        let mut matches = self.palette_matches(path, prefix);
        matches.sort_by_key(|candidate| (candidate.group.order(), candidate.source_order));
        matches
            .into_iter()
            .map(|candidate| candidate.item)
            .collect()
    }

    /// Return the best match without changing the display order of the
    /// candidate list. Match quality chooses the initial selection; navigation
    /// then advances through the rows in the order the renderer shows them.
    pub fn palette_best_match(&self, path: &CommandPath, prefix: &str) -> Option<CompletionItem> {
        let mut matches = self.palette_matches(path, prefix);
        matches.sort_by_key(|candidate| {
            palette_rank(candidate.group, &candidate.indices, candidate.source_order)
        });
        matches.into_iter().next().map(|candidate| candidate.item)
    }

    /// Return the character positions the palette matcher highlights for one
    /// candidate. Keeping this beside [`Self::palette_completion`] ensures the
    /// row renderer and the reducer use the same subsequence definition.
    pub fn palette_match_indices(&self, item: &CompletionItem, prefix: &str) -> Option<Vec<usize>> {
        palette_match_indices_for(self.palette_item_name(item)?, prefix)
    }

    /// Suggest a few close root/child names when a fuzzy query has no result.
    /// This is deliberately a small local edit-distance calculation: the
    /// no-match path is infrequent, and a dependency for spelling suggestions
    /// would cost more than the feature is worth.
    pub fn palette_near_misses(
        &self,
        path: &CommandPath,
        prefix: &str,
        limit: usize,
    ) -> Vec<CompletionItem> {
        let mut ranked = Vec::new();
        let mut source_order = 0usize;
        for group in &self.groups {
            if is_immediate_child(group.path(), path)
                && let Some(segment) = group.path().segment(path.segment_count())
            {
                ranked.push((
                    edit_distance(segment, prefix),
                    group.palette_group().order(),
                    source_order,
                    CompletionItem::Group(group.id().clone()),
                ));
            }
            source_order += 1;
        }
        for command in &self.commands {
            if is_immediate_child(command.path(), path)
                && let Some(segment) = command.path().segment(path.segment_count())
            {
                ranked.push((
                    edit_distance(segment, prefix),
                    command.palette_group().order(),
                    source_order,
                    CompletionItem::Command(command.id().clone()),
                ));
            }
            source_order += 1;
        }
        ranked.sort_by_key(|(distance, group, source, _)| (*distance, *group, *source));
        ranked
            .into_iter()
            .take(limit)
            .map(|(_, _, _, item)| item)
            .collect()
    }

    pub fn palette_group(&self, item: &CompletionItem) -> Option<PaletteGroup> {
        match item {
            CompletionItem::Group(id) => self.group(id).map(GroupDescriptor::palette_group),
            CompletionItem::Command(id) => self.command(id).map(CommandDescriptor::palette_group),
            CompletionItem::ArgumentValue { command, .. } => {
                self.command(command).map(CommandDescriptor::palette_group)
            }
        }
    }

    pub fn palette_affordance(&self, item: &CompletionItem) -> Option<PaletteAffordance> {
        match item {
            CompletionItem::Group(_) => Some(PaletteAffordance::Open),
            CompletionItem::Command(id) => {
                self.command(id).map(CommandDescriptor::palette_affordance)
            }
            CompletionItem::ArgumentValue { command, .. } => self
                .command(command)
                .map(CommandDescriptor::palette_affordance),
        }
    }

    pub fn palette_risk(&self, item: &CompletionItem) -> Option<PaletteRisk> {
        match item {
            CompletionItem::Group(_) => Some(PaletteRisk::None),
            CompletionItem::Command(id) => self.command(id).map(CommandDescriptor::palette_risk),
            CompletionItem::ArgumentValue { command, .. } => {
                self.command(command).map(CommandDescriptor::palette_risk)
            }
        }
    }

    pub fn argument_values(&self, command: &CommandId, prefix: &str) -> Vec<CompletionItem> {
        let Some(descriptor) = self.command(command) else {
            return Vec::new();
        };
        let schema = match descriptor.schema() {
            ArgumentSchema::Enum(schema) | ArgumentSchema::OptionalEnum(schema) => schema,
            _ => return Vec::new(),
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

    fn palette_item_name<'a>(&'a self, item: &'a CompletionItem) -> Option<&'a str> {
        match item {
            CompletionItem::Group(id) => self
                .group(id)
                .and_then(|descriptor| descriptor.path().last_segment()),
            CompletionItem::Command(id) => self
                .command(id)
                .and_then(|descriptor| descriptor.path().last_segment()),
            CompletionItem::ArgumentValue { value, .. } => Some(value.as_ref()),
        }
    }

    fn palette_matches(&self, path: &CommandPath, prefix: &str) -> Vec<PaletteMatch> {
        let mut matches = Vec::new();
        let mut source_order = 0usize;

        for group in &self.groups {
            if is_immediate_child(group.path(), path)
                && let Some(segment) = group.path().segment(path.segment_count())
                && let Some(indices) = palette_match_indices_for(segment, prefix)
            {
                matches.push(PaletteMatch {
                    group: group.palette_group(),
                    indices,
                    source_order,
                    item: CompletionItem::Group(group.id().clone()),
                });
            }
            source_order += 1;
        }
        for command in &self.commands {
            if is_immediate_child(command.path(), path)
                && let Some(segment) = command.path().segment(path.segment_count())
                && let Some(indices) = palette_match_indices_for(segment, prefix)
            {
                matches.push(PaletteMatch {
                    group: command.palette_group(),
                    indices,
                    source_order,
                    item: CompletionItem::Command(command.id().clone()),
                });
            }
            source_order += 1;
        }
        matches
    }
}

fn is_immediate_child(path: &CommandPath, parent: &CommandPath) -> bool {
    path.segment_count() == parent.segment_count() + 1 && path.starts_with_path(parent)
}

struct PaletteMatch {
    group: PaletteGroup,
    indices: Vec<usize>,
    source_order: usize,
    item: CompletionItem,
}

fn palette_rank(
    group: PaletteGroup,
    indices: &[usize],
    source_order: usize,
) -> (usize, usize, usize, usize, usize) {
    let prefix_rank = usize::from(
        !indices
            .iter()
            .enumerate()
            .all(|(index, matched)| index == *matched),
    );
    let gaps = indices
        .windows(2)
        .map(|pair| pair[1].saturating_sub(pair[0] + 1))
        .sum();
    let span = indices
        .last()
        .zip(indices.first())
        .map_or(0, |(last, first)| last.saturating_sub(*first));
    (prefix_rank, gaps, span, group.order(), source_order)
}

fn palette_match_indices_for(candidate: &str, prefix: &str) -> Option<Vec<usize>> {
    if prefix.is_empty() {
        return Some(Vec::new());
    }
    let query = prefix.chars().collect::<Vec<_>>();
    let mut query_index = 0usize;
    let mut matches = Vec::with_capacity(query.len());
    for (candidate_index, candidate_character) in candidate.chars().enumerate() {
        if candidate_character.eq_ignore_ascii_case(&query[query_index]) {
            matches.push(candidate_index);
            query_index += 1;
            if query_index == query.len() {
                return Some(matches);
            }
        }
    }
    None
}

fn edit_distance(left: &str, right: &str) -> usize {
    let right = right.chars().collect::<Vec<_>>();
    let mut previous = (0..=right.len()).collect::<Vec<_>>();
    for (left_index, left_character) in left.chars().enumerate() {
        let mut current = vec![left_index + 1; right.len() + 1];
        for (right_index, right_character) in right.iter().enumerate() {
            let substitution = usize::from(!left_character.eq_ignore_ascii_case(right_character));
            current[right_index + 1] = (previous[right_index + 1] + 1)
                .min(current[right_index] + 1)
                .min(previous[right_index] + substitution);
        }
        previous = current;
    }
    previous[right.len()]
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
        ArgumentSchema::OptionalEnum(schema) => {
            if args.is_empty() {
                Vec::new()
            } else {
                if args.len() > 1 {
                    return Err(CommandParseError::ExtraArguments);
                }
                let Some(value) = schema.resolve(args[0]) else {
                    return Err(CommandParseError::InvalidArgument(args[0].to_string()));
                };
                vec![ParsedArgument::Enum(Arc::from(value.canonical()))]
            }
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
        // The one optional positional argument: none, or exactly one. A second
        // token is rejected so `/diff a b` cannot be miscounted as a path.
        ArgumentSchema::OptionalText => {
            if args.is_empty() {
                Vec::new()
            } else {
                if args.len() > 1 {
                    return Err(CommandParseError::ExtraArguments);
                }
                vec![ParsedArgument::Text(args[0].to_string())]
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

#[cfg(test)]
use pluto_engine::config::ModelDescriptor;
#[cfg(test)]
use pluto_tui::theme::ThemeCatalog;
#[cfg(test)]
use std::collections::BTreeMap;

#[cfg(test)]
pub fn test_registry() -> Arc<CommandRegistry> {
    Arc::new(
        builtin_registry(
            &ThemeCatalog::load(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .expect("workspace root")
                    .join("pluto-tui"),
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
    fn palette_completion_uses_display_order_and_best_match_prefers_prefix() {
        let registry = test_registry();

        assert_eq!(
            registry.palette_completion(&CommandPath::root(), "d"),
            vec![
                CompletionItem::Command(CommandId::new(DIFF_COMMAND).unwrap()),
                CompletionItem::Group(GroupId::new("pluto.provider").unwrap()),
                CompletionItem::Command(CommandId::new(MODEL_SELECT_COMMAND).unwrap()),
                CompletionItem::Command(CommandId::new(EXPAND_COMMAND).unwrap()),
            ]
        );
        assert_eq!(
            registry.palette_best_match(&CommandPath::root(), "d"),
            Some(CompletionItem::Command(
                CommandId::new(DIFF_COMMAND).unwrap()
            ))
        );
    }

    #[test]
    fn builtins_are_catalog_backed_and_deterministic() {
        let registry = test_registry();
        assert_eq!(registry.commands().len(), 19);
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
                tool_support: pluto_engine::config::CapabilityEvidence::Supported,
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
                tool_support: pluto_engine::config::CapabilityEvidence::Supported,
                ..Default::default()
            },
        );
        let catalog = ThemeCatalog::load(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .expect("workspace root")
                .join("pluto-tui"),
        );
        let registry = builtin_registry(&catalog, &models, &[]).unwrap();

        // Models appear in catalog order (already `provider/model`-sorted), so
        // same-provider ids are adjacent instead of interleaved.
        let command = registry.command_by_str(MODEL_SELECT_COMMAND).unwrap();
        let ArgumentSchema::OptionalEnum(schema) = command.schema() else {
            panic!("model command must be an optional enum");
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

    /// Registering two commands on one path, or a group on a path a command
    /// already holds, is an authoring mistake that must name itself rather than
    /// leaving whichever entry lost the race silently missing from the palette.
    ///
    /// Worth separating from the scaffolding it resembles: identifier *format*
    /// checks over constructors that no longer validate assert nothing, but
    /// collision detection is live behavior in `build`, so these four errors
    /// need coverage of their own.
    #[test]
    fn build_reports_what_collided_and_with_what() {
        let path = |segments: &[&str]| CommandPath::new(segments.iter().copied()).unwrap();
        let command = |id: &str, segments: &[&str]| {
            CommandDescriptor::new(
                CommandId::new(id).unwrap(),
                path(segments),
                "a summary",
                ArgumentSchema::None,
                CommandOrigin::BuiltIn,
            )
            .unwrap()
        };
        let group = |id: &str, segments: &[&str]| {
            GroupDescriptor::new(
                GroupId::new(id).unwrap(),
                path(segments),
                "a summary",
                CommandOrigin::BuiltIn,
            )
            .unwrap()
        };

        assert!(matches!(
            CommandRegistryBuilder::new()
                .command(command("pluto.one", &["one"]))
                .command(command("pluto.one", &["two"]))
                .build(),
            Err(RegistryError::DuplicateCommandId(_))
        ));
        assert!(matches!(
            CommandRegistryBuilder::new()
                .command(command("pluto.one", &["same"]))
                .command(command("pluto.two", &["same"]))
                .build(),
            Err(RegistryError::DuplicatePath(_))
        ));
        // A group over a command's exact path: reported as a collision, which
        // says something else already owns it.
        assert!(matches!(
            CommandRegistryBuilder::new()
                .command(command("pluto.one", &["shared"]))
                .group(group("pluto.group", &["shared"]))
                .build(),
            Err(RegistryError::PathCollision(_))
        ));
        // Two groups on one path: a plain duplicate, and a distinct error from
        // the case above so a reader can tell which kind of clash happened.
        assert!(matches!(
            CommandRegistryBuilder::new()
                .group(group("pluto.alpha", &["dup"]))
                .group(group("pluto.beta", &["dup"]))
                .build(),
            Err(RegistryError::DuplicateGroupId(_) | RegistryError::DuplicatePath(_))
        ));
        assert!(matches!(
            CommandRegistryBuilder::new()
                .group(group("pluto.same", &["a"]))
                .group(group("pluto.same", &["b"]))
                .build(),
            Err(RegistryError::DuplicateGroupId(_))
        ));
        // A command whose path is a *prefix* of another is legal: `/model` and
        // `/model save` both ship.
        assert!(
            CommandRegistryBuilder::new()
                .command(command("pluto.model", &["model"]))
                .command(command("pluto.model.save", &["model", "save"]))
                .build()
                .is_ok()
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

    /// `/diff` takes at most one free-text argument, kept whole (a path may
    /// carry a slash); a second token is an error, not a second path.
    #[test]
    fn diff_parses_with_or_without_a_path() {
        let registry = test_registry();
        assert!(registry.command_by_str(DIFF_COMMAND).is_some());

        let none = parse(&registry, "/diff").unwrap();
        assert_eq!(none.command().as_str(), DIFF_COMMAND);
        assert!(none.arguments().is_empty());

        let tracked = parse(&registry, "/diff src/main.rs").unwrap();
        assert_eq!(
            tracked.arguments(),
            &[ParsedArgument::Text("src/main.rs".to_string())]
        );

        assert!(matches!(
            parse(&registry, "/diff a b"),
            Err(CommandParseError::ExtraArguments)
        ));
    }
}
