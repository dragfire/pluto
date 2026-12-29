//! Finding skills in their source directories, highest precedence first.

use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::frontmatter::{self, Parsed};
use super::{
    MAX_SKILL_FILE_BYTES, MAX_SKILLS, MAX_SOURCE_ENTRIES, MAX_TOTAL_BODY_BYTES, SkillCatalog,
    SkillEntry, SkillFailure, SkillFailureKind, SkillName, SkillSource, manifest,
};
use crate::access::PromptSourcePaths;
use crate::bounded_file::{self, ReadError};

pub(super) const FILE_NAME: &str = "SKILL.md";
/// The directories of a project that hold skills, highest precedence first.
const PROJECT_DIRECTORIES: [&str; 3] = [".pluto", ".agents", ".claude"];
const HOME_DIRECTORIES: [&str; 2] = [".agents", ".claude"];

/// Where skills may come from. The workspace, extra, and protected roots are
/// canonical.
#[derive(Debug, Clone)]
pub(crate) struct SkillRoots {
    pub(crate) workspace: PathBuf,
    /// Extra read roots that are discovery sources.
    pub(crate) extra_roots: Vec<PathBuf>,
    pub(crate) protected: Vec<PathBuf>,
    pub(crate) sources: PromptSourcePaths,
}

#[derive(Debug, Default)]
pub(crate) struct LoadedSkills {
    pub(crate) catalog: SkillCatalog,
    pub(crate) failures: Vec<SkillFailure>,
}

/// Reads every skill source. Blocking.
pub(crate) fn load(roots: &SkillRoots) -> LoadedSkills {
    let sources: Vec<_> = sources(roots)
        .into_iter()
        .map(|source| {
            let directory = resolve_source(&source, &roots.protected);
            (source, directory)
        })
        .collect();
    let searched = sources
        .iter()
        .filter_map(|(_, directory)| directory.as_ref().ok()?.clone())
        .collect();
    let mut loader = Loader::new(&roots.protected, searched);
    for (source, directory) in sources {
        let scan = match directory {
            Ok(Some(directory)) => loader.scan(&source, directory),
            Ok(None) => Scan::Continue,
            Err(kind) => {
                loader.fail(source.directory, kind);
                Scan::Continue
            }
        };
        if scan.is_full() {
            break;
        }
    }
    LoadedSkills {
        catalog: loader.catalog,
        failures: loader.failures,
    }
}

struct Source {
    directory: PathBuf,
    kind: SkillSource,
    /// The project a source belongs to and must resolve inside, so a repository
    /// cannot name a directory elsewhere on the machine. Home sources have none.
    project: Option<PathBuf>,
    /// Loadable although it lies in a protected root: `~/.pluto` is protected
    /// from tools, not from this loader.
    allowed: Option<PathBuf>,
}

fn sources(roots: &SkillRoots) -> Vec<Source> {
    let in_project = |root: &PathBuf, directory: &str, kind| Source {
        directory: root.join(directory).join("skills"),
        kind,
        project: Some(root.clone()),
        allowed: None,
    };
    let mut extra_roots: Vec<&PathBuf> = roots
        .extra_roots
        .iter()
        .filter(|root| **root != roots.workspace)
        .collect();
    extra_roots.sort();
    let mut sources = Vec::new();
    for directory in PROJECT_DIRECTORIES {
        sources.push(in_project(
            &roots.workspace,
            directory,
            SkillSource::Workspace,
        ));
    }
    for directory in PROJECT_DIRECTORIES {
        sources.extend(
            extra_roots
                .iter()
                .map(|root| in_project(root, directory, SkillSource::ExtraRoot)),
        );
    }
    if let Some(pluto_home) = &roots.sources.pluto_home {
        let pluto_home =
            std::fs::canonicalize(pluto_home).unwrap_or_else(|_| pluto_home.to_path_buf());
        let directory = pluto_home.join("skills");
        sources.push(Source {
            allowed: Some(directory.clone()),
            directory,
            project: None,
            kind: SkillSource::PlutoHome,
        });
    }
    if let Some(home) = &roots.sources.home_dir {
        for directory in HOME_DIRECTORIES {
            sources.push(Source {
                directory: home.join(directory).join("skills"),
                kind: SkillSource::Home,
                project: None,
                allowed: None,
            });
        }
    }
    sources
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scan {
    Continue,
    Full,
}

impl Scan {
    fn is_full(self) -> bool {
        self == Self::Full
    }
}

struct Loader<'a> {
    protected: &'a [PathBuf],
    /// Every canonical source directory. A skill may be a link to one in any of
    /// them.
    searched: Vec<PathBuf>,
    /// Canonical source and skill directories already handled, so one skill
    /// reached twice is not its own duplicate.
    seen_sources: HashSet<PathBuf>,
    seen_skills: HashSet<PathBuf>,
    /// The path that holds each name, including names of hidden skills.
    taken: BTreeMap<SkillName, PathBuf>,
    body_bytes: usize,
    catalog: SkillCatalog,
    failures: Vec<SkillFailure>,
}

impl<'a> Loader<'a> {
    fn new(protected: &'a [PathBuf], searched: Vec<PathBuf>) -> Self {
        Self {
            protected,
            searched,
            seen_sources: HashSet::new(),
            seen_skills: HashSet::new(),
            taken: BTreeMap::new(),
            body_bytes: 0,
            catalog: SkillCatalog::default(),
            failures: Vec::new(),
        }
    }

    fn fail(&mut self, path: impl Into<PathBuf>, kind: SkillFailureKind) {
        self.failures.push(SkillFailure {
            path: path.into(),
            kind,
        });
    }

    /// Takes in the skills of `source`, whose canonical path is `directory`.
    fn scan(&mut self, source: &Source, directory: PathBuf) -> Scan {
        if !self.seen_sources.insert(directory.clone()) {
            return Scan::Continue;
        }
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                self.fail(directory, SkillFailureKind::Unreadable(error.kind()));
                return Scan::Continue;
            }
        };
        let mut names = Vec::new();
        for entry in entries {
            match entry {
                Ok(_) if names.len() == MAX_SOURCE_ENTRIES => {
                    let limit = MAX_SOURCE_ENTRIES;
                    self.fail(&directory, SkillFailureKind::TooManyEntries { limit });
                    break;
                }
                Ok(entry) => names.push(entry.file_name()),
                Err(error) => {
                    self.fail(&directory, SkillFailureKind::Unreadable(error.kind()));
                    break;
                }
            }
        }
        names.sort();
        for name in names {
            if self
                .add(source, &directory, &directory.join(&name), name.to_str())
                .is_full()
            {
                return Scan::Full;
            }
        }
        Scan::Continue
    }

    /// Takes in `entry`, a direct child of the canonical source `directory`.
    fn add(
        &mut self,
        source: &Source,
        directory: &Path,
        entry: &Path,
        directory_name: Option<&str>,
    ) -> Scan {
        let refused = |path: &Path| is_refused(path, self.protected, source.allowed.as_deref());
        let (root, target) = match resolve_skill(directory, &self.searched, entry, refused) {
            Ok(Some(found)) => found,
            Ok(None) => return Scan::Continue,
            Err((path, kind)) => {
                self.fail(path, kind);
                return Scan::Continue;
            }
        };
        if !self.seen_skills.insert(root.clone()) {
            return Scan::Continue;
        }
        let path = entry.join(FILE_NAME);
        let parsed = read(&target).and_then(|text| frontmatter::parse(&text, directory_name));
        let (name, skill) = match parsed {
            Err(kind) => {
                self.fail(path, kind);
                return Scan::Continue;
            }
            Ok(Parsed::Hidden(name)) => {
                tracing::debug!(path = %path.display(), "leaving out a skill the model may not start");
                match name {
                    Some(name) => (name, None),
                    None => return Scan::Continue,
                }
            }
            Ok(Parsed::Skill {
                name,
                description,
                body,
            }) => (name, Some((description, body))),
        };
        if let Some(winner) = self.taken.get(&name).cloned() {
            tracing::warn!(%name, winner = %winner.display(), shadowed = %path.display(), "a skill name is taken twice");
            self.fail(path, SkillFailureKind::Shadowed { name, winner });
            return Scan::Continue;
        }
        let Some((description, body)) = skill else {
            self.taken.insert(name, path);
            return Scan::Continue;
        };
        if self.catalog.entries.len() == MAX_SKILLS {
            let limit = MAX_SKILLS;
            self.fail(path, SkillFailureKind::TooManySkills { limit });
            return Scan::Full;
        }
        // Taken even when the body does not fit: a lower source must not
        // silently stand in for this skill.
        self.taken.insert(name.clone(), path.clone());
        if self.body_bytes + body.len() > MAX_TOTAL_BODY_BYTES {
            let limit = MAX_TOTAL_BODY_BYTES;
            self.fail(path, SkillFailureKind::BodyBudget { limit });
            return Scan::Continue;
        }
        self.body_bytes += body.len();
        let manifest = manifest::build(&root, |path| {
            is_refused(path, self.protected, source.allowed.as_deref())
        });
        self.catalog.entries.insert(
            name.clone(),
            SkillEntry {
                name,
                description,
                source: source.kind,
                root,
                body,
                manifest,
            },
        );
        Scan::Continue
    }
}

fn is_refused(path: &Path, protected: &[PathBuf], allowed: Option<&Path>) -> bool {
    protected.iter().any(|root| path.starts_with(root))
        && !allowed.is_some_and(|allowed| path.starts_with(allowed))
}

/// The canonical source directory, or `None` when there is none.
fn resolve_source(
    source: &Source,
    protected: &[PathBuf],
) -> Result<Option<PathBuf>, SkillFailureKind> {
    let unreadable = |error: std::io::Error| SkillFailureKind::Unreadable(error.kind());
    match source.directory.symlink_metadata() {
        Ok(_) => {}
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => return Err(unreadable(error)),
    }
    let directory = std::fs::canonicalize(&source.directory).map_err(unreadable)?;
    if is_refused(&directory, protected, source.allowed.as_deref()) {
        return Err(SkillFailureKind::Protected);
    }
    if source
        .project
        .as_ref()
        .is_some_and(|project| !directory.starts_with(project))
    {
        return Err(SkillFailureKind::OutsideRoot);
    }
    if !directory.is_dir() {
        return Err(SkillFailureKind::NotADirectory);
    }
    Ok(Some(directory))
}

/// The canonical skill directory and `SKILL.md` behind `entry`, or `None` when
/// it is not a skill. It must lie in `source` or directly in another of the
/// `searched` directories.
fn resolve_skill(
    source: &Path,
    searched: &[PathBuf],
    entry: &Path,
    refused: impl Fn(&Path) -> bool,
) -> Result<Option<(PathBuf, PathBuf)>, (PathBuf, SkillFailureKind)> {
    let unreadable = |path: &Path, error: std::io::Error| {
        (
            path.to_path_buf(),
            SkillFailureKind::Unreadable(error.kind()),
        )
    };
    let linked = entry
        .symlink_metadata()
        .map_err(|error| unreadable(entry, error))?
        .is_symlink();
    let root = if linked {
        std::fs::canonicalize(entry).map_err(|error| unreadable(entry, error))?
    } else {
        entry.to_path_buf()
    };
    if !root.is_dir() {
        return Ok(None);
    }
    let is_skill_elsewhere = searched
        .iter()
        .any(|directory| root.parent() == Some(directory));
    if !root.starts_with(source) && !is_skill_elsewhere {
        return Err((entry.to_path_buf(), SkillFailureKind::OutsideRoot));
    }
    if refused(&root) {
        return Err((entry.to_path_buf(), SkillFailureKind::Protected));
    }
    let file = root.join(FILE_NAME);
    let path = entry.join(FILE_NAME);
    match file.symlink_metadata() {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unreadable(&path, error)),
    }
    let target = std::fs::canonicalize(&file).map_err(|error| unreadable(&path, error))?;
    if !target.starts_with(&root) {
        return Err((path, SkillFailureKind::OutsideRoot));
    }
    if refused(&target) {
        return Err((path, SkillFailureKind::Protected));
    }
    Ok(Some((root, target)))
}

fn read(target: &Path) -> Result<String, SkillFailureKind> {
    let bytes =
        bounded_file::read_prefix(target, MAX_SKILL_FILE_BYTES).map_err(|error| match error {
            ReadError::NotRegularFile => SkillFailureKind::NotRegularFile,
            ReadError::Io(kind) => SkillFailureKind::Unreadable(kind),
        })?;
    if bytes.len() > MAX_SKILL_FILE_BYTES {
        let limit = MAX_SKILL_FILE_BYTES;
        return Err(SkillFailureKind::TooLarge { limit });
    }
    String::from_utf8(bytes).map_err(|_| SkillFailureKind::NotUtf8)
}
