//! The set of agents a run can choose between, and where each came from.
//!
//! Discovery is frontend-neutral by design: the TUI picker, `--agent` on a
//! headless run, an ACP session, and a pipeline node all read the same catalog,
//! so an agent a user wrote once is available everywhere without being
//! registered a second time.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use super::markdown;
use super::spec::{AgentSpec, RESERVED_AGENTS, ToolFilter};
use super::tool_pattern::ToolFilterError;

/// Where a definition came from. Carried past loading because it is what makes
/// a collision message actionable — "duplicate agent 'reviewer'" is useless
/// without the two files that define it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentSource {
    /// Compiled into the engine (`build`, `plan`).
    BuiltIn,
    /// An `[[agents]]` entry in `config.toml`.
    Config,
    /// A file in the agents directory.
    Markdown(PathBuf),
    /// A file named explicitly, e.g. `--agent-file`.
    File(PathBuf),
}

impl fmt::Display for AgentSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BuiltIn => write!(formatter, "built-in"),
            Self::Config => write!(formatter, "config.toml [[agents]]"),
            Self::Markdown(path) | Self::File(path) => write!(formatter, "{}", path.display()),
        }
    }
}

/// Failures loading or resolving an agent definition.
///
/// Every variant that can name a file names it: the path is the only detail
/// that turns "invalid frontmatter" into something a user can act on, and it is
/// gone by the time the error reaches the top of the stack.
#[derive(Debug, thiserror::Error)]
pub enum AgentCatalogError {
    #[error("failed to read agent directory {path}")]
    ReadDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to read agent file {path}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("agent file {path} does not start with a `+++` frontmatter block")]
    MissingFrontmatter { path: PathBuf },
    #[error("agent file {path} has an unterminated `+++` frontmatter block")]
    UnterminatedFrontmatter { path: PathBuf },
    #[error("invalid frontmatter in agent file {path}")]
    Frontmatter {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("agent file {path} has an invalid tools list: {reason}")]
    InvalidTools {
        path: PathBuf,
        reason: ToolFilterError,
    },
    #[error("agent file {path} has an empty body; the body is the system prompt")]
    EmptyBody { path: PathBuf },
    #[error("agent file {path} has no name and no usable file stem")]
    MissingName { path: PathBuf },
    // Named `origin`, not `source`: thiserror reads a field called `source` as
    // the error cause chain, and `AgentSource` is not an error.
    #[error("agent name '{name}' is reserved for the built-in agent (defined by {origin})")]
    ReservedName { name: String, origin: AgentSource },
    #[error("duplicate agent name '{name}': defined by {first} and by {second}")]
    DuplicateName {
        name: String,
        first: AgentSource,
        second: AgentSource,
    },
    #[error("unknown agent: {0}")]
    Unknown(String),
}

/// One agent the user can select, plus the provenance and blurb the frontends
/// display.
#[derive(Debug, Clone)]
pub struct AgentDefinition {
    spec: AgentSpec,
    source: AgentSource,
    description: Option<String>,
}

impl AgentDefinition {
    pub(super) fn new(spec: AgentSpec, source: AgentSource, description: Option<String>) -> Self {
        Self {
            spec,
            source,
            description,
        }
    }

    /// The spec as authored, with its provider possibly still unpinned. Use
    /// [`AgentCatalog::resolve`] to get one that is runnable.
    pub fn spec(&self) -> &AgentSpec {
        &self.spec
    }

    pub fn name(&self) -> &str {
        &self.spec.name
    }

    pub fn source(&self) -> &AgentSource {
        &self.source
    }

    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }
}

/// Every agent available to this run, in discovery order.
///
/// Order is display order and cycle order — built-ins first, then config, then
/// the agents directory alphabetically. Stable across restarts, so Shift+Tab
/// lands somewhere predictable rather than wherever a hash map happened to put
/// things.
#[derive(Debug, Default)]
pub struct AgentCatalog {
    entries: Vec<AgentDefinition>,
    by_name: HashMap<String, usize>,
}

impl AgentCatalog {
    pub fn builder() -> AgentCatalogBuilder {
        AgentCatalogBuilder::default()
    }

    pub fn get(&self, name: &str) -> Option<&AgentDefinition> {
        self.by_name.get(name).map(|index| &self.entries[*index])
    }

    pub fn entries(&self) -> impl Iterator<Item = &AgentDefinition> {
        self.entries.iter()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn index_of(&self, name: &str) -> Option<usize> {
        self.by_name.get(name).copied()
    }

    /// The next agent after `name`, wrapping. `None` when `name` is unknown, so
    /// a frontend cycling from a stale selection gets a checked miss rather
    /// than a silent jump to the first entry.
    pub fn next_after(&self, name: &str) -> Option<&AgentDefinition> {
        let index = self.index_of(name)?;
        self.entries.get((index + 1) % self.entries.len())
    }

    /// Produce a runnable spec for `name` on `model`.
    ///
    /// An agent that pinned a provider keeps it; one that did not gets `model`.
    /// That substitution is what makes "which agent" and "which model" separate
    /// choices — without it, switching agents would silently switch models to
    /// whatever the agent's author happened to be using.
    pub fn resolve(&self, name: &str, model: &str) -> Result<AgentSpec, AgentCatalogError> {
        let definition = self
            .get(name)
            .ok_or_else(|| AgentCatalogError::Unknown(name.to_string()))?;
        let mut spec = definition.spec.clone();
        if spec.provider.is_empty() {
            spec.provider = model.to_string();
        }
        Ok(spec)
    }
}

/// Accumulates definitions in precedence order and rejects collisions as it
/// goes, so a catalog that exists is a catalog that is valid.
#[derive(Debug, Default)]
pub struct AgentCatalogBuilder {
    entries: Vec<AgentDefinition>,
    by_name: HashMap<String, usize>,
    failures: Vec<AgentLoadFailure>,
}

/// One discovered agent file that could not be loaded, and why.
///
/// Mirrors `ProviderFailure`: a configurable entry that is unusable is
/// reported beside the usable ones rather than replacing them. `reason` is
/// already rendered — it names the file and what is wrong with it, which is
/// the whole remedy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLoadFailure {
    pub path: PathBuf,
    pub reason: String,
}

impl AgentCatalogBuilder {
    /// The built-in `build` and `plan` agents. Their names are reserved, so
    /// this must run before any user-supplied source for the reservation to be
    /// enforceable.
    pub fn with_builtins(mut self) -> Self {
        for spec in [AgentSpec::build(), AgentSpec::plan()] {
            let description = Some(
                match spec.tools {
                    ToolFilter::All => "Full-access coding agent",
                    _ => "Read-only planning agent",
                }
                .to_string(),
            );
            // Built-ins cannot collide with anything: nothing has been inserted
            // yet, and their two names differ.
            self.insert_unchecked(AgentDefinition::new(
                spec,
                AgentSource::BuiltIn,
                description,
            ));
        }
        self
    }

    pub fn with_config_agents(mut self, specs: &[AgentSpec]) -> Result<Self, AgentCatalogError> {
        for spec in specs {
            self.insert(AgentDefinition::new(
                spec.clone(),
                AgentSource::Config,
                None,
            ))?;
        }
        Ok(self)
    }

    /// Load every `*.md` in `dir`, sorted by file name.
    ///
    /// A missing directory is not an error — most installs will never create
    /// one — but an unreadable directory is, because silently running with no
    /// custom agents is indistinguishable from a typo in the path.
    pub fn with_directory(mut self, dir: impl AsRef<Path>) -> Result<Self, AgentCatalogError> {
        let dir = dir.as_ref();
        let read = match std::fs::read_dir(dir) {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(self),
            Err(source) => {
                return Err(AgentCatalogError::ReadDir {
                    path: dir.to_path_buf(),
                    source,
                });
            }
        };

        let mut paths = Vec::new();
        for entry in read {
            let entry = entry.map_err(|source| AgentCatalogError::ReadDir {
                path: dir.to_path_buf(),
                source,
            })?;
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "md") {
                paths.push(path);
            }
        }
        // `read_dir` order is filesystem order, which differs between machines.
        // Cycle order is user-visible, so it has to be sorted.
        paths.sort();

        for path in paths {
            let source = AgentSource::Markdown(path.clone());
            // Per file, collected rather than propagated: this directory is
            // *discovered*, so one file being edited must not make every other
            // agent — including the built-ins already inserted — unavailable.
            // An explicitly requested file is a different contract; see
            // `with_file`.
            match load(&path, source).and_then(|definition| {
                self.insert(definition)?;
                Ok(())
            }) {
                Ok(()) => {}
                Err(error) => self.failures.push(AgentLoadFailure {
                    path,
                    reason: error.to_string(),
                }),
            }
        }
        Ok(self)
    }

    /// Load one explicitly named file (`--agent-file`).
    ///
    /// Unlike the directory and config sources, this one may shadow a built-in:
    /// naming a file on the command line is an unambiguous, one-shot decision,
    /// and overriding the stock `build` prompt for a single run is the reason
    /// the flag exists. It still cannot silently shadow — the override is
    /// logged.
    pub fn with_file(mut self, path: impl AsRef<Path>) -> Result<Self, AgentCatalogError> {
        let path = path.as_ref();
        let definition = load(path, AgentSource::File(path.to_path_buf()))?;
        if let Some(index) = self.by_name.get(definition.name()).copied() {
            tracing::warn!(
                agent = definition.name(),
                shadowed = %self.entries[index].source(),
                path = %path.display(),
                "agent file overrides an existing agent definition"
            );
            self.entries[index] = definition;
            return Ok(self);
        }
        self.insert_unchecked(definition);
        Ok(self)
    }

    /// The discovered files that could not be loaded, in directory order.
    pub fn failures(&self) -> &[AgentLoadFailure] {
        &self.failures
    }

    pub fn build(self) -> AgentCatalog {
        AgentCatalog {
            entries: self.entries,
            by_name: self.by_name,
        }
    }

    /// Insert with the collision rules that apply to persistent user sources.
    ///
    /// Both failures are hard rather than "last one wins": two files claiming
    /// one name is a mistake, and resolving it by precedence would make editing
    /// the wrong file look like a change that did nothing.
    fn insert(&mut self, definition: AgentDefinition) -> Result<(), AgentCatalogError> {
        if RESERVED_AGENTS.contains(&definition.name()) {
            return Err(AgentCatalogError::ReservedName {
                name: definition.name().to_string(),
                origin: definition.source.clone(),
            });
        }
        if let Some(index) = self.by_name.get(definition.name()) {
            return Err(AgentCatalogError::DuplicateName {
                name: definition.name().to_string(),
                first: self.entries[*index].source.clone(),
                second: definition.source,
            });
        }
        self.insert_unchecked(definition);
        Ok(())
    }

    fn insert_unchecked(&mut self, definition: AgentDefinition) {
        self.by_name
            .insert(definition.name().to_string(), self.entries.len());
        self.entries.push(definition);
    }
}

fn load(path: &Path, source: AgentSource) -> Result<AgentDefinition, AgentCatalogError> {
    let contents = std::fs::read_to_string(path).map_err(|error| AgentCatalogError::Io {
        path: path.to_path_buf(),
        source: error,
    })?;
    markdown::parse(path, &contents, source)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::budget::PromptTurnBudget;

    fn spec(name: &str, provider: &str) -> AgentSpec {
        AgentSpec {
            name: name.to_string(),
            provider: provider.to_string(),
            system_prompt: "prompt".to_string(),
            tools: ToolFilter::All,
            budget: PromptTurnBudget::default(),
            max_history_bytes: None,
        }
    }

    fn write(dir: &Path, name: &str, body: &str) {
        std::fs::write(dir.join(name), body).expect("write agent file");
    }

    /// Discovery must not propagate the first per-file error: one bad unused
    /// agent file would make every other agent — the built-ins included —
    /// unavailable, and the session would not start.
    #[test]
    fn one_unloadable_file_does_not_discard_the_agents_beside_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(
            dir.path().join("healthy.md"),
            "+++\nname = \"healthy\"\ndescription = \"d\"\n+++\nPrompt.\n",
        )
        .expect("write");
        std::fs::write(dir.path().join("broken.md"), "no frontmatter here\n").expect("write");
        // A reserved name is the other per-file refusal, and it comes from
        // `insert` rather than `load` — both have to be collected.
        std::fs::write(
            dir.path().join("reserved.md"),
            "+++\nname = \"build\"\ndescription = \"d\"\n+++\nPrompt.\n",
        )
        .expect("write");

        let builder = AgentCatalog::builder()
            .with_builtins()
            .with_directory(dir.path())
            .expect("a directory of mixed files still loads");

        let failed: Vec<_> = builder
            .failures()
            .iter()
            .map(|failure| {
                failure
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(failed, vec!["broken.md", "reserved.md"]);
        let catalog = builder.build();
        assert!(
            catalog.get("healthy").is_some(),
            "the valid file was discarded"
        );
        assert!(catalog.get("build").is_some(), "a built-in was discarded");
    }

    #[test]
    fn a_bad_tool_pattern_is_reported_against_its_file_and_spares_the_others() {
        let dir = tempfile::tempdir().expect("temp dir");
        write(dir.path(), "a.md", "+++\ntools = [\"read_*\"]\n+++\nA.\n");
        write(
            dir.path(),
            "b.md",
            "+++\ntools = [\"mcp__github__*\"]\n+++\nB.\n",
        );

        let builder = AgentCatalog::builder()
            .with_builtins()
            .with_directory(dir.path())
            .expect("a bad pattern is reported, not fatal");

        let [failure] = builder.failures() else {
            panic!("one failure, not {:?}", builder.failures());
        };
        let bad = dir.path().join("a.md");
        assert_eq!(failure.path, bad);
        assert!(failure.reason.contains("`read_*`"), "{}", failure.reason);
        let catalog = builder.build();
        let names: Vec<_> = catalog.entries().map(AgentDefinition::name).collect();
        assert_eq!(names, ["build", "plan", "b"]);

        assert!(matches!(
            AgentCatalog::builder().with_file(&bad),
            Err(AgentCatalogError::InvalidTools { path, .. }) if path == bad
        ));
    }

    /// The other half of the contract: a file the user *asked* for is a hard
    /// failure, because silently ignoring it would run a different agent than
    /// the one requested.
    #[test]
    fn an_explicitly_requested_file_still_fails_loudly() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("requested.md");
        std::fs::write(&path, "no frontmatter here\n").expect("write");

        let outcome = AgentCatalog::builder().with_builtins().with_file(&path);

        assert!(matches!(
            outcome,
            Err(AgentCatalogError::MissingFrontmatter { .. })
        ));
    }

    #[test]
    fn built_ins_lead_the_catalog_in_a_stable_order() {
        let catalog = AgentCatalog::builder().with_builtins().build();
        let names: Vec<_> = catalog.entries().map(AgentDefinition::name).collect();
        assert_eq!(names, vec!["build", "plan"]);
    }

    #[test]
    fn markdown_agents_load_sorted_after_config_agents() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "zeta.md", "+++\n+++\nZeta.\n");
        write(dir.path(), "alpha.md", "+++\n+++\nAlpha.\n");
        write(dir.path(), "notes.txt", "not an agent");

        let catalog = AgentCatalog::builder()
            .with_builtins()
            .with_config_agents(&[spec("configured", "openrouter")])
            .expect("config agents")
            .with_directory(dir.path())
            .expect("directory")
            .build();

        let names: Vec<_> = catalog.entries().map(AgentDefinition::name).collect();
        assert_eq!(names, vec!["build", "plan", "configured", "alpha", "zeta"]);
    }

    #[test]
    fn a_missing_agents_directory_is_not_an_error() {
        let catalog = AgentCatalog::builder()
            .with_builtins()
            .with_directory("/nonexistent/pluto/agents")
            .expect("missing directory is fine")
            .build();
        assert_eq!(catalog.len(), 2);
    }

    #[test]
    fn a_markdown_agent_may_not_take_a_reserved_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "plan.md", "+++\n+++\nMine.\n");

        let builder = AgentCatalog::builder()
            .with_builtins()
            .with_directory(dir.path())
            .expect("a rejected file is reported, not fatal");

        // Refused and reported, rather than refused and fatal: it is one file
        // in a discovered directory. The built-in it tried to take the
        // name of is the thing that must survive.
        let failure = builder.failures().first().expect("the file is reported");
        assert!(failure.reason.contains("reserved"), "{failure:?}");
        assert_eq!(failure.path, dir.path().join("plan.md"));
        let catalog = builder.build();
        assert!(matches!(
            catalog.get("plan").expect("the built-in survives").source(),
            AgentSource::BuiltIn
        ));
    }

    #[test]
    fn the_same_name_from_config_and_markdown_is_refused_and_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "reviewer.md", "+++\n+++\nMine.\n");

        let builder = AgentCatalog::builder()
            .with_builtins()
            .with_config_agents(&[spec("reviewer", "openrouter")])
            .expect("config agents")
            .with_directory(dir.path())
            .expect("a duplicate file is reported, not fatal");

        // The first definition wins and the second is named, so which one is
        // live stays deterministic — the config entry, because it was
        // inserted first.
        let failure = builder.failures().first().expect("the file is reported");
        assert!(failure.reason.contains("reviewer"), "{failure:?}");
        let catalog = builder.build();
        assert!(matches!(
            catalog.get("reviewer").expect("one survives").source(),
            AgentSource::Config
        ));
    }

    /// `--agent-file` is the one source allowed to win, because naming a file
    /// on the command line is unambiguous about intent.
    #[test]
    fn an_explicit_agent_file_may_shadow_a_built_in() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "plan.md", "+++\n+++\nMy planner.\n");

        let catalog = AgentCatalog::builder()
            .with_builtins()
            .with_file(dir.path().join("plan.md"))
            .expect("explicit file may shadow")
            .build();

        assert_eq!(catalog.len(), 2);
        assert_eq!(
            catalog.get("plan").expect("plan").spec().system_prompt,
            "My planner."
        );
    }

    /// The built-ins must follow the active model like everything else.
    ///
    /// The case no other test covers: resolving a *built-in* against a model.
    /// A built-in carrying a literal provider placeholder resolves to that
    /// placeholder, which reaches the provider registry and fails every session
    /// with `unknown provider: <placeholder>`.
    #[test]
    fn a_built_in_resolves_onto_the_active_model_rather_than_a_placeholder() {
        let catalog = AgentCatalog::builder().with_builtins().build();
        for name in ["build", "plan"] {
            let spec = catalog
                .resolve(name, "opencode/qwen")
                .unwrap_or_else(|_| panic!("resolve {name}"));
            assert_eq!(spec.provider, "opencode/qwen", "{name} kept a placeholder");
        }
    }

    /// No built-in may ship a pinned provider: a hard-coded id cannot be right
    /// for an install whose catalog does not contain it.
    #[test]
    fn built_ins_ship_unpinned() {
        let catalog = AgentCatalog::builder().with_builtins().build();
        for definition in catalog.entries() {
            assert_eq!(
                definition.spec().provider,
                "",
                "built-in '{}' pins a provider",
                definition.name()
            );
        }
    }

    #[test]
    fn resolve_substitutes_the_active_model_only_when_no_provider_was_pinned() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "free.md", "+++\n+++\nFollows the model.\n");
        write(
            dir.path(),
            "pinned.md",
            "+++\nprovider = \"openrouter\"\n+++\nPinned.\n",
        );

        let catalog = AgentCatalog::builder()
            .with_directory(dir.path())
            .expect("directory")
            .build();

        assert_eq!(
            catalog
                .resolve("free", "opencode/qwen")
                .expect("free")
                .provider,
            "opencode/qwen"
        );
        assert_eq!(
            catalog
                .resolve("pinned", "opencode/qwen")
                .expect("pinned")
                .provider,
            "openrouter"
        );
    }

    #[test]
    fn resolving_an_unknown_agent_names_it() {
        let catalog = AgentCatalog::builder().with_builtins().build();
        let error = catalog
            .resolve("nope", "openrouter")
            .expect_err("unknown agent");
        assert!(error.to_string().contains("nope"));
    }

    #[test]
    fn cycling_wraps_and_reports_an_unknown_starting_point() {
        let catalog = AgentCatalog::builder().with_builtins().build();
        assert_eq!(
            catalog.next_after("build").map(AgentDefinition::name),
            Some("plan")
        );
        assert_eq!(
            catalog.next_after("plan").map(AgentDefinition::name),
            Some("build")
        );
        assert!(catalog.next_after("ghost").is_none());
    }
}
