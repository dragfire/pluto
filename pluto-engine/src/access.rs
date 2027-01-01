//! Host-supplied path sources and workspace read-root assembly.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use thiserror::Error;

use crate::instructions::InstructionFailure;
use crate::mcp::{McpServerState, McpServerStatus};
use crate::skills::SkillFailure;

/// Host-resolved directories for prompt and cache source paths. The engine never
/// discovers home directories from ambient process state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptSourcePaths {
    pub pluto_home: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalAccessMode {
    RejectOutsideConfiguredRoots,
    ScopedApprovalInteractive,
}

/// Whether the frontend shows the user which files a session answer to an
/// external read would cover. That answer is offered only if it does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReadScopeDisplay {
    #[default]
    NotShown,
    Shown,
}

/// Whether a user can answer while a call waits. The host declares it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ApprovalPrompts {
    /// Nobody can be asked, whatever `--yolo` or `tools.approval` say.
    #[default]
    Unavailable,
    Interactive {
        read_scope: ReadScopeDisplay,
    },
}

/// What decides whether external files may be asked for.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExternalAccessInputs {
    pub(crate) prompts: ApprovalPrompts,
    /// `access.enabled_external_approvals`.
    pub(crate) enabled: bool,
    /// The runtime plays back a script instead of running tools.
    pub(crate) offline: bool,
}

impl ExternalAccessInputs {
    /// The only place that chooses the mode of a runtime.
    pub(crate) fn select(self) -> (ExternalAccessMode, ReadScopeDisplay) {
        match self.prompts {
            ApprovalPrompts::Interactive { read_scope } if self.enabled && !self.offline => {
                (ExternalAccessMode::ScopedApprovalInteractive, read_scope)
            }
            ApprovalPrompts::Interactive { .. } | ApprovalPrompts::Unavailable => (
                ExternalAccessMode::RejectOutsideConfiguredRoots,
                ReadScopeDisplay::NotShown,
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptExternalAccess {
    ConfiguredRootsOnly,
    ScopedApprovalAvailable,
}

impl From<ExternalAccessMode> for PromptExternalAccess {
    fn from(mode: ExternalAccessMode) -> Self {
        match mode {
            ExternalAccessMode::RejectOutsideConfiguredRoots => Self::ConfiguredRootsOnly,
            ExternalAccessMode::ScopedApprovalInteractive => Self::ScopedApprovalAvailable,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DependencyCacheKind {
    CargoRegistrySrc,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("unknown dependency cache kind '{0}' (supported: cargo_registry)")]
pub struct DependencyCacheError(pub String);

impl FromStr for DependencyCacheKind {
    type Err = DependencyCacheError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "cargo_registry" => Ok(Self::CargoRegistrySrc),
            other => Err(DependencyCacheError(other.to_string())),
        }
    }
}

impl DependencyCacheKind {
    pub fn relative_dir(self) -> &'static Path {
        match self {
            Self::CargoRegistrySrc => Path::new(".cargo/registry/src"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathFailureSource {
    ExtraReadRoot,
    DependencyCache,
}

impl std::fmt::Display for PathFailureSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ExtraReadRoot => "access.extra_read_roots",
            Self::DependencyCache => "access.dependency_caches",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PathFailureKind {
    #[error("path could not be resolved: {detail}")]
    Unresolvable { detail: String },
    #[error("path is not an existing directory")]
    NotADirectory,
    #[error("path lies inside a protected root")]
    Protected,
    #[error("dependency cache home directory was not supplied")]
    HomeDirUnavailable,
    #[error("{0}")]
    InvalidCacheKind(#[from] DependencyCacheError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathSourceFailure {
    pub path: String,
    pub source: PathFailureSource,
    pub kind: PathFailureKind,
}

impl std::fmt::Display for PathSourceFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({}): {}", self.path, self.source, self.kind)
    }
}

/// The selected agent and model cannot fit a request in the model window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestBudgetFailure {
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapabilityReport {
    pub request_budget: Option<RequestBudgetFailure>,
    pub path_failures: Vec<PathSourceFailure>,
    /// Every configured server as it was once the runtime was ready, also the
    /// usable ones.
    pub mcp: Vec<McpServerStatus>,
    pub instructions: Vec<InstructionFailure>,
    pub skills: Vec<SkillFailure>,
}

const REPORT_MAX_ITEMS: usize = 20;
const REPORT_MAX_BYTES: usize = 16 * 1024;
/// Room left in each line's share for a host's own prefix.
const REPORT_PREFIX_BYTES: usize = 32;

impl CapabilityReport {
    /// Warning lines for a host to show: at most 20 failures and a count of
    /// the rest, 16 KiB in all, with control characters removed. A request
    /// budget failure comes first.
    pub fn warning_lines(&self) -> Vec<String> {
        let line_limit = REPORT_MAX_BYTES / (REPORT_MAX_ITEMS + 1) - REPORT_PREFIX_BYTES;
        let budget = self
            .request_budget
            .iter()
            .map(|failure| failure.reason.clone());
        let paths = self
            .path_failures
            .iter()
            .map(|failure| format!("skipped read root {failure}"));
        let servers = self.mcp.iter().filter_map(failed_server);
        let instructions = self
            .instructions
            .iter()
            .map(|failure| format!("{} instructions {failure}", failure.kind.outcome()));
        let skills = self
            .skills
            .iter()
            .map(|failure| format!("{} skill {failure}", failure.kind.outcome()));
        let tools = self.mcp.iter().flat_map(missing_tools);
        let mut failures = budget
            .chain(paths)
            .chain(servers)
            .chain(instructions)
            .chain(skills)
            .chain(tools);
        let mut lines = failures
            .by_ref()
            .take(REPORT_MAX_ITEMS)
            .map(|line| {
                let mut line = line.replace(|c: char| c.is_control(), "?");
                line.truncate(line.floor_char_boundary(line_limit));
                line
            })
            .collect::<Vec<_>>();
        let rest = failures.count();
        if rest > 0 {
            lines.push(format!("and {rest} more"));
        }
        lines
    }
}

fn failed_server(server: &McpServerStatus) -> Option<String> {
    match &server.state {
        McpServerState::Failed(failure) => Some(format!("skipped {failure}")),
        McpServerState::Untrusted => Some(format!(
            "skipped MCP server `{}` from .mcp.json: not approved (`pluto run` and `pluto acp` need --trust-project-mcp)",
            server.name
        )),
        McpServerState::Connected { .. }
        | McpServerState::Closed { .. }
        | McpServerState::Unreached { .. }
        | McpServerState::Disabled => None,
    }
}

/// At most two lines for a server, however many of its tools are left out.
fn missing_tools(server: &McpServerStatus) -> impl Iterator<Item = String> {
    let skipped = server.skipped_tools.split_first().map(|(first, more)| {
        let more = match more.len() {
            0 => String::new(),
            1 => " (and 1 more tool of this server)".to_string(),
            more => format!(" (and {more} more tools of this server)"),
        };
        format!("skipped {first}{more}")
    });
    let partial = server.partial.as_ref().map(|reason| {
        format!(
            "MCP server `{}` may offer more tools than Pluto has read: {reason}",
            server.name
        )
    });
    skipped.into_iter().chain(partial)
}

/// Existing protected state roots (`~/.pluto` and `~/.visor`) computed from a
/// host-supplied home path.
pub fn protected_state_roots(home: &Path) -> Vec<PathBuf> {
    crate::tools::sandbox::protected_state_roots(home)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadRootSource {
    Workspace,
    ConfigExtra,
    RuntimeExtra,
    /// Opt-in dependency cache directory: readable by tools, never a source
    /// for instruction or skill discovery.
    DependencyCache,
}

impl ReadRootSource {
    pub fn is_discovery_source(self) -> bool {
        matches!(
            self,
            Self::Workspace | Self::ConfigExtra | Self::RuntimeExtra
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadRootEntry {
    pub path: PathBuf,
    pub source: ReadRootSource,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfiguredReadRoots {
    pub entries: Vec<ReadRootEntry>,
    pub failures: Vec<PathSourceFailure>,
}

impl ConfiguredReadRoots {
    pub fn paths(&self) -> Vec<PathBuf> {
        self.entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect()
    }

    /// Roots eligible for instruction and skill discovery. Cache-only roots
    /// never become discovery sources.
    pub fn discovery_paths(&self) -> Vec<PathBuf> {
        self.entries
            .iter()
            .filter(|entry| entry.source.is_discovery_source())
            .map(|entry| entry.path.clone())
            .collect()
    }
}

/// The canonical spelling of every protected root, including ones that do not
/// exist yet: the nearest existing ancestor is canonicalized and the missing
/// components are appended. A protected root is never dropped.
pub(crate) fn normalize_protected_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots
        .iter()
        .map(|root| normalize_protected_root(root))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub(crate) fn normalize_protected_root(root: &Path) -> PathBuf {
    let absolute = std::path::absolute(root).unwrap_or_else(|error| {
        tracing::warn!(path = %root.display(), %error, "keeping a protected root as written");
        root.to_path_buf()
    });
    let mut ancestor = absolute.as_path();
    let mut missing = Vec::new();
    loop {
        match std::fs::canonicalize(ancestor) {
            Ok(mut canonical) => {
                canonical.extend(missing.iter().rev());
                return canonical;
            }
            Err(error) => {
                let (Some(parent), Some(name)) = (ancestor.parent(), ancestor.file_name()) else {
                    tracing::warn!(path = %root.display(), %error, "keeping a protected root as written");
                    return absolute;
                };
                missing.push(name);
                ancestor = parent;
            }
        }
    }
}

/// Whether the canonical `path` is one of `roots` or lies in one, under any name.
///
/// Canonicalization keeps macOS firmlinks (`/System/Volumes/Data/Users` is
/// `/Users`) and bind mounts. It also cannot correct the case of a name that
/// does not exist yet, so the missing part of a root is compared without case.
///
/// Unless a prefix already decides it, this takes one metadata lookup for each
/// ancestor of `path` and one or two for each root. No result is kept, because
/// a root can be created or replaced at any time.
pub(crate) fn lies_in_any(path: &Path, roots: &[impl AsRef<Path>]) -> bool {
    if roots.iter().any(|root| path.starts_with(root)) {
        return true;
    }
    if roots.is_empty() {
        return false;
    }
    let ancestors: Vec<(&Path, Identity)> = path
        .ancestors()
        .filter_map(|ancestor| Some((ancestor, identity(ancestor)?)))
        .collect();
    roots.iter().any(|root| {
        let root = root.as_ref();
        let Some((existing, root_identity)) = root
            .ancestors()
            .find_map(|ancestor| Some((ancestor, identity(ancestor)?)))
        else {
            return false;
        };
        let missing = caseless_names_below(root, existing);
        ancestors
            .iter()
            .filter(|(_, identity)| *identity == root_identity)
            .any(|(ancestor, _)| caseless_names_below(path, ancestor).starts_with(&missing))
    })
}

/// Whether the canonical directory `dir` contains `path` or is it, under any
/// name.
///
/// A folder above a macOS firmlink contains everything behind it, although no
/// ancestor of the firmlinked name is that folder.
pub(crate) fn contains(dir: &Path, path: &Path) -> bool {
    lies_in_any(path, &[dir])
        || data_volume_name(path).is_some_and(|other_name| lies_in_any(&other_name, &[dir]))
}

/// The name of `path` on the macOS data volume, if it is there.
fn data_volume_name(path: &Path) -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let other_name = Path::new("/System/Volumes/Data").join(path.strip_prefix("/").ok()?);
    (identity(&other_name)? == identity(path)?).then_some(other_name)
}

/// Protected directories as a walk meets them.
///
/// The walk must not start inside one. A walk only descends through
/// directories, so comparing each directory is enough to find one under another
/// name. That is one metadata lookup for each directory.
#[derive(Debug)]
pub(crate) struct ProtectedInWalk {
    roots: Vec<PathBuf>,
    identities: Vec<Identity>,
}

impl ProtectedInWalk {
    pub(crate) fn new(roots: &[PathBuf]) -> Self {
        Self {
            roots: roots.to_vec(),
            identities: roots.iter().filter_map(|root| identity(root)).collect(),
        }
    }

    pub(crate) fn hides(&self, path: &Path, is_dir: bool) -> bool {
        self.roots.iter().any(|root| path.starts_with(root))
            || (is_dir
                && !self.identities.is_empty()
                && identity(path).is_some_and(|identity| self.identities.contains(&identity)))
    }
}

fn caseless_names_below(path: &Path, ancestor: &Path) -> Vec<String> {
    path.strip_prefix(ancestor)
        .iter()
        .flat_map(|names| names.components())
        // Both ways: lowercasing alone keeps `ſ` and uppercasing alone keeps
        // the Kelvin sign, which macOS treats as `s` and `k`.
        .map(|name| name.as_os_str().to_string_lossy().to_lowercase())
        .map(|name| name.to_uppercase())
        .collect()
}

/// Equal for two paths that lead to the same file or directory.
#[cfg(unix)]
type Identity = crate::pinned::FileId;

#[cfg(not(unix))]
type Identity = PathBuf;

#[cfg(unix)]
fn identity(path: &Path) -> Option<Identity> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(crate::pinned::FileId::from(&metadata))
}

#[cfg(not(unix))]
fn identity(path: &Path) -> Option<Identity> {
    std::fs::canonicalize(path).ok()
}

/// Canonicalize `configured_read_roots`: `workspace_root` first, then sorted
/// unique canonical extra roots (config extras, host runtime extras, and opt-in
/// dependency cache directories), skipping invalid candidates into failures.
/// Each root keeps its source so cache-only roots never feed instruction or
/// skill discovery.
pub fn assemble_configured_read_roots(
    workspace_root: &Path,
    config_extra_roots: &[PathBuf],
    runtime_extra_roots: &[PathBuf],
    dependency_caches: &[String],
    protected_roots: &[PathBuf],
    sources: &PromptSourcePaths,
) -> ConfiguredReadRoots {
    let workspace_root =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let protected_roots = &normalize_protected_roots(protected_roots);
    let mut failures = Vec::new();
    let mut extra: BTreeMap<PathBuf, ReadRootSource> = BTreeMap::new();

    let candidates: Vec<(PathBuf, ReadRootSource)> = config_extra_roots
        .iter()
        .cloned()
        .map(|p| (p, ReadRootSource::ConfigExtra))
        .chain(
            runtime_extra_roots
                .iter()
                .cloned()
                .map(|p| (p, ReadRootSource::RuntimeExtra)),
        )
        .collect();

    for (candidate, source) in candidates {
        let failure_source = match source {
            ReadRootSource::DependencyCache => PathFailureSource::DependencyCache,
            _ => PathFailureSource::ExtraReadRoot,
        };
        add_root_candidate(
            &candidate,
            failure_source,
            source,
            &workspace_root,
            protected_roots,
            &mut extra,
            &mut failures,
        );
    }

    for cache_name in dependency_caches {
        let source = PathFailureSource::DependencyCache;
        let kind = match cache_name.parse::<DependencyCacheKind>() {
            Ok(kind) => kind,
            Err(error) => {
                failures.push(PathSourceFailure {
                    path: cache_name.chars().take(128).collect(),
                    source,
                    kind: PathFailureKind::from(error),
                });
                continue;
            }
        };
        let Some(home) = sources.home_dir.as_ref() else {
            failures.push(PathSourceFailure {
                path: cache_name.chars().take(128).collect(),
                source,
                kind: PathFailureKind::HomeDirUnavailable,
            });
            continue;
        };
        let candidate = home.join(kind.relative_dir());
        add_root_candidate(
            &candidate,
            source,
            ReadRootSource::DependencyCache,
            &workspace_root,
            protected_roots,
            &mut extra,
            &mut failures,
        );
    }

    let mut entries = Vec::with_capacity(extra.len() + 1);
    entries.push(ReadRootEntry {
        path: workspace_root,
        source: ReadRootSource::Workspace,
    });
    entries.extend(
        extra
            .into_iter()
            .map(|(path, source)| ReadRootEntry { path, source }),
    );
    ConfiguredReadRoots { entries, failures }
}

fn add_root_candidate(
    candidate: &Path,
    failure_source: PathFailureSource,
    root_source: ReadRootSource,
    workspace_root: &Path,
    protected_roots: &[PathBuf],
    extra: &mut BTreeMap<PathBuf, ReadRootSource>,
    failures: &mut Vec<PathSourceFailure>,
) {
    let display = candidate.display().to_string();
    // A relative root is relative to the workspace, not to wherever the host
    // process happens to run.
    let canonical = match std::fs::canonicalize(workspace_root.join(candidate)) {
        Ok(path) => path,
        Err(error) => {
            failures.push(PathSourceFailure {
                path: display,
                source: failure_source,
                kind: PathFailureKind::Unresolvable {
                    detail: error.to_string(),
                },
            });
            return;
        }
    };
    if canonical == workspace_root {
        return;
    }
    if !canonical.is_dir() {
        failures.push(PathSourceFailure {
            path: display,
            source: failure_source,
            kind: PathFailureKind::NotADirectory,
        });
        return;
    }
    if lies_in_any(&canonical, protected_roots) {
        failures.push(PathSourceFailure {
            path: display,
            source: failure_source,
            kind: PathFailureKind::Protected,
        });
        return;
    }
    extra.entry(canonical).or_insert(root_source);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_root_inside_a_symlinked_protected_root_is_refused_and_siblings_survive() {
        let directory = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(directory.path()).unwrap();
        let workspace = base.join("workspace");
        std::fs::create_dir_all(base.join("home/.pluto/inner")).unwrap();
        std::fs::create_dir_all(base.join("docs")).unwrap();
        std::fs::create_dir(&workspace).unwrap();
        std::os::unix::fs::symlink(base.join("home"), base.join("alias")).unwrap();

        let roots = assemble_configured_read_roots(
            &workspace,
            &[
                base.join("home/.pluto/inner"),
                base.join("absent"),
                PathBuf::from("../docs"),
            ],
            &[],
            &[],
            &[base.join("alias/.pluto")],
            &PromptSourcePaths::default(),
        );

        assert_eq!(roots.paths(), [workspace, base.join("docs")]);
        assert_eq!(roots.failures.len(), 2, "{:?}", roots.failures);
        assert_eq!(roots.failures[0].kind, PathFailureKind::Protected);
        assert!(matches!(
            roots.failures[1].kind,
            PathFailureKind::Unresolvable { .. }
        ));
    }

    #[test]
    fn a_root_covers_whole_names_and_missing_ones_in_any_case() {
        let directory = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(directory.path()).unwrap();
        let state = base.join("state");
        std::fs::create_dir(&state).unwrap();
        let missing = base.join("Task/sKills");
        for (path, root, covered) in [
            ("state", &state, true),
            ("state/a/b", &state, true),
            ("state2", &state, false),
            ("state2/a", &state, false),
            ("", &state, false),
            ("Task/sKills", &missing, true),
            ("Task/sKills/new", &missing, true),
            ("tASK/SkILLS/new", &missing, true),
            ("Tas\u{212a}/\u{17f}kills/new", &missing, true),
            ("Task", &missing, false),
            ("Task/other", &missing, false),
            ("Task/skills2", &missing, false),
        ] {
            let path = base.join(path);
            assert_eq!(lies_in_any(&path, &[root]), covered, "{}", path.display());
            assert_eq!(contains(root, &path), covered, "{}", path.display());
        }
        assert!(contains(Path::new("/"), &state));
        assert!(lies_in_any(&state, &[&missing, &state]));
        assert!(!lies_in_any(&state, &[] as &[PathBuf]));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_root_covers_its_second_name_on_the_data_volume() {
        let data = Path::new("/System/Volumes/Data");
        let directory = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(directory.path()).unwrap();
        let state = base.join("state");
        let missing = base.join("missing/inner");
        std::fs::create_dir(&state).unwrap();
        let second = |path: &Path| data.join(path.strip_prefix("/").unwrap());
        assert_ne!(std::fs::canonicalize(second(&state)).unwrap(), state);

        for (path, root, covered) in [
            (second(&state), &state, true),
            (second(&state.join("a/b")), &state, true),
            (state.join("a"), &second(&state), true),
            (second(&base.join("state2")), &state, false),
            (second(&missing.join("new")), &missing, true),
            (second(&base.join("MISSING/Inner")), &missing, true),
            (second(&base.join("missing/other")), &missing, false),
        ] {
            assert_eq!(lies_in_any(&path, &[root]), covered, "{}", path.display());
        }
        for (folder, covered) in [
            ("/", true),
            ("/System", true),
            ("/System/Volumes", true),
            ("/System/Volumes/Data", true),
            ("/System/Volumes/Data/private", true),
            ("/System/Library", false),
        ] {
            assert_eq!(contains(Path::new(folder), &state), covered, "{folder}");
        }

        let walk = ProtectedInWalk::new(std::slice::from_ref(&state));
        assert!(walk.hides(&second(&state), true));
        assert!(!walk.hides(&second(&base), true));
        assert!(walk.hides(&state.join("a"), false));
    }

    #[test]
    fn the_report_is_bounded_and_free_of_control_characters() {
        let failure = PathSourceFailure {
            path: format!("\u{1b}[2J{}", "é".repeat(4_000)),
            source: PathFailureSource::ExtraReadRoot,
            kind: PathFailureKind::NotADirectory,
        };
        let report = CapabilityReport {
            path_failures: vec![failure; 25],
            ..CapabilityReport::default()
        };

        let lines = report.warning_lines();

        assert_eq!(lines.len(), 21);
        assert_eq!(lines[20], "and 5 more");
        assert!(lines.iter().map(|line| line.len() + 32).sum::<usize>() <= 16 * 1024);
        assert!(lines.iter().all(|line| !line.contains('\u{1b}')));
    }

    #[test]
    fn a_request_budget_failure_leads_the_report_within_the_same_bounds() {
        let failure = PathSourceFailure {
            path: "é".repeat(4_000),
            source: PathFailureSource::ExtraReadRoot,
            kind: PathFailureKind::NotADirectory,
        };
        let report = CapabilityReport {
            request_budget: Some(RequestBudgetFailure {
                reason: format!("too big\u{1b}{}", "é".repeat(4_000)),
            }),
            path_failures: vec![failure; 20],
            ..CapabilityReport::default()
        };

        let lines = report.warning_lines();

        assert_eq!(lines.len(), 21);
        assert!(lines[0].starts_with("too big?"), "{}", lines[0]);
        assert_eq!(lines[20], "and 1 more");
        assert!(lines.iter().map(|line| line.len() + 32).sum::<usize>() <= 16 * 1024);
    }

    #[test]
    fn skill_failures_follow_the_others_and_are_counted() {
        let skill = SkillFailure {
            path: PathBuf::from("/w/\u{1b}skill"),
            kind: crate::skills::SkillFailureKind::EmptyBody,
        };
        let report = CapabilityReport {
            skills: vec![skill; 23],
            ..CapabilityReport::default()
        };

        let lines = report.warning_lines();

        assert_eq!(lines.len(), 21);
        assert_eq!(
            lines[0],
            "skipped skill /w/?skill: nothing follows the frontmatter"
        );
        assert_eq!(lines[20], "and 3 more");
    }

    #[test]
    fn mcp_servers_are_reported_when_something_is_missing() {
        use crate::mcp::{McpError, McpServerError, McpServerFailure, McpServerSource};
        use crate::mcp::{McpToolError, McpToolFailure, McpTransportKind, PartialList};

        let server = |name: &str, state| McpServerStatus {
            name: name.to_string(),
            transport: Some(McpTransportKind::Stdio),
            state,
            skipped_tools: Vec::new(),
            partial: None,
        };
        let skipped = |count| {
            let failure = |index| {
                let name = format!("t{index}\u{1b}");
                McpToolFailure::new("some".parse().unwrap(), &name, McpToolError::NoRoom)
            };
            (0..count).map(failure).collect::<Vec<_>>()
        };
        let reason = McpServerError::Handshake(McpError::Unreachable);
        let failure = McpServerFailure::new("web", [McpServerSource::GlobalConfig], reason);
        let mut some = server("some", McpServerState::Connected { tools: 1 });
        some.skipped_tools = skipped(1);
        some.partial = Some(PartialList::TooManyPages { max: 100 });
        let report = |mcp| CapabilityReport {
            mcp,
            ..CapabilityReport::default()
        };

        let good = [
            server("a", McpServerState::Connected { tools: 3 }),
            server("b", McpServerState::Disabled),
        ];
        assert_eq!(report(good.to_vec()).warning_lines(), [""; 0]);

        let failed = server("web", McpServerState::Failed(failure.clone()));
        let untrusted = server("project", McpServerState::Untrusted);
        let lines = report(vec![
            good[0].clone(),
            some.clone(),
            failed.clone(),
            untrusted,
        ])
        .warning_lines();
        let [web, project, tool, partial] = &lines[..] else {
            panic!("{lines:?}");
        };
        assert_eq!(*web, format!("skipped {failure}"));
        assert_eq!(
            *project,
            "skipped MCP server `project` from .mcp.json: not approved (`pluto run` and `pluto acp` need --trust-project-mcp)"
        );
        assert!(
            tool.starts_with("skipped tool `t0\\u{1b}` of MCP server `some`: "),
            "{tool}"
        );
        assert!(!tool.contains("more tool"), "{tool}");
        assert!(
            partial.starts_with("MCP server `some` may offer more tools than Pluto has read: "),
            "{partial}"
        );

        for (count, more) in [
            (2, "(and 1 more tool of this server)"),
            (500, "(and 499 more tools of this server)"),
        ] {
            some.skipped_tools = skipped(count);
            let lines = report(vec![some.clone()]).warning_lines();
            assert_eq!(lines.len(), 2);
            assert!(lines[0].ends_with(more), "{lines:?}");
        }
        let lines = report(vec![failed; 24]).warning_lines();
        assert_eq!((lines.len(), lines[20].as_str()), (21, "and 4 more"));
    }

    #[test]
    fn instruction_failures_share_the_report_bounds_and_are_counted() {
        let path_failure = PathSourceFailure {
            path: "/root".to_string(),
            source: PathFailureSource::ExtraReadRoot,
            kind: PathFailureKind::NotADirectory,
        };
        let instruction = InstructionFailure {
            path: PathBuf::from("/w/\u{1b}AGENTS.md"),
            kind: crate::instructions::InstructionFailureKind::NotUtf8,
        };
        let report = CapabilityReport {
            path_failures: vec![path_failure; 19],
            instructions: vec![instruction; 4],
            ..CapabilityReport::default()
        };

        let lines = report.warning_lines();

        assert_eq!(lines.len(), 21);
        assert_eq!(
            lines[19],
            "skipped instructions /w/?AGENTS.md: not valid UTF-8"
        );
        assert_eq!(lines[20], "and 3 more");
    }
}
