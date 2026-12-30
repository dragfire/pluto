//! The folder walk behind `list_directory` and `search_files`.
//!
//! Both kinds of folder give the same entries in the same order, so the tools
//! do not tell them apart. The workspace and the configured read roots are
//! walked by path. A folder the user approved is walked through open
//! directories instead: a path can be swapped for a link during the walk, and
//! the approval covers that folder only.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::overrides::Override;
use ignore::{Match, WalkBuilder};

#[cfg(test)]
use super::race;
use super::reach::{open_expected, replaced};
use crate::access::ProtectedInWalk;
use crate::bounded_file::ReadError;
use crate::pinned::{self, EntryKind, EntryStat, FileId, FileIdentity, PinnedDir};

/// Each level of an external walk holds one open directory.
const MAX_OPEN_LEVELS: usize = 100;
const MAX_IGNORE_FILE_BYTES: u64 = 1024 * 1024;

/// What a result says if [`Walk::left_out`] is true.
pub(crate) const LEFT_OUT_NOTE: &str = "Protected paths, credential files, and folders that could \
                                        not be read are not included.";

#[derive(Debug, Default)]
pub(crate) struct WalkOptions {
    /// The folder's own entries are at depth 1.
    pub(crate) max_depth: Option<usize>,
    /// Include hidden entries and those an ignore file excludes.
    pub(crate) include_ignored: bool,
    /// These decide before the ignore files do.
    pub(crate) globs: Option<Override>,
}

pub(crate) enum Walk {
    Configured(Box<ignore::Walk>),
    External(Box<ExternalWalk>),
}

impl Walk {
    pub(super) fn configured(
        root: &Path,
        options: WalkOptions,
        protected_roots: &[PathBuf],
    ) -> Self {
        let mut builder = WalkBuilder::new(root);
        builder
            .sort_by_file_path(Path::cmp)
            .max_depth(options.max_depth);
        if options.include_ignored {
            builder.standard_filters(false);
        }
        if let Some(globs) = options.globs {
            builder.overrides(globs);
        }
        let protected = ProtectedInWalk::new(protected_roots);
        builder.filter_entry(move |entry| {
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            !protected.hides(entry.path(), is_dir)
        });
        Self::Configured(Box::new(builder.build()))
    }

    pub(super) fn external(
        root: &Path,
        expected: FileIdentity,
        options: WalkOptions,
        withheld: Withheld,
    ) -> Result<Self> {
        let walk = ExternalWalk::new(root, expected, options, withheld)?;
        Ok(Self::External(Box::new(walk)))
    }

    /// Whether the walk so far passed over something in an external folder
    /// that the approval does not cover or that could not be read.
    pub(crate) fn left_out(&self) -> bool {
        match self {
            Self::Configured(_) => false,
            Self::External(walk) => walk.left_out,
        }
    }
}

impl Iterator for Walk {
    type Item = Result<WalkEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Configured(walk) => walk.next().map(|entry| Ok(WalkEntry::Configured(entry?))),
            Self::External(walk) => walk.next().map(|entry| Ok(WalkEntry::External(entry))),
        }
    }
}

pub(crate) enum WalkEntry {
    Configured(ignore::DirEntry),
    External(ExternalEntry),
}

impl WalkEntry {
    /// 0 for what the walk started at.
    pub(crate) fn depth(&self) -> usize {
        match self {
            Self::Configured(entry) => entry.depth(),
            Self::External(entry) => entry.depth,
        }
    }

    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Configured(entry) => entry.path(),
            Self::External(entry) => &entry.path,
        }
    }

    pub(crate) fn is_dir(&self) -> bool {
        match self {
            Self::Configured(entry) => entry.file_type().is_some_and(|kind| kind.is_dir()),
            Self::External(entry) => entry.stat.kind == EntryKind::Directory,
        }
    }

    pub(crate) fn is_file(&self) -> bool {
        match self {
            Self::Configured(entry) => entry.file_type().is_some_and(|kind| kind.is_file()),
            Self::External(entry) => entry.stat.kind == EntryKind::File,
        }
    }

    pub(crate) fn size(&self) -> Option<u64> {
        match self {
            Self::Configured(entry) => entry.metadata().ok().map(|metadata| metadata.len()),
            Self::External(entry) => Some(entry.stat.size),
        }
    }

    pub(crate) fn open(&self) -> io::Result<File> {
        match self {
            Self::Configured(entry) => File::open(entry.path()),
            Self::External(entry) => entry.open(),
        }
    }
}

/// Paths that approval of a folder does not cover, under any name.
#[derive(Debug)]
pub(super) struct Withheld {
    /// Also catches a path that is created during the walk.
    paths: Vec<PathBuf>,
    /// Taken at the start, for a path met under another name.
    ids: HashSet<FileId>,
}

impl Withheld {
    pub(super) fn new<'a>(paths: impl Iterator<Item = &'a PathBuf>) -> Self {
        let paths: Vec<PathBuf> = paths.cloned().collect();
        let ids = paths
            .iter()
            // A store can itself be a link, and both ends are meant.
            .flat_map(|path| [std::fs::metadata(path), std::fs::symlink_metadata(path)])
            .filter_map(|metadata| FileIdentity::of(&metadata.ok()?).ok())
            .map(FileIdentity::id)
            .collect();
        Self { paths, ids }
    }

    fn covers(&self, path: &Path, id: FileId) -> bool {
        self.ids.contains(&id) || self.paths.iter().any(|withheld| path.starts_with(withheld))
    }
}

pub(crate) struct ExternalWalk {
    options: WalkOptions,
    withheld: Withheld,
    levels: Vec<Level>,
    below_repository: bool,
    /// What the next step yields or enters before anything else.
    pending: Option<Pending>,
    left_out: bool,
}

enum Pending {
    Yield(ExternalEntry),
    Enter(ExternalEntry),
}

struct Level {
    directory: Arc<PinnedDir>,
    path: PathBuf,
    names: std::vec::IntoIter<OsString>,
    rules: Option<Arc<IgnoreRules>>,
}

#[derive(Clone)]
pub(crate) struct ExternalEntry {
    directory: Arc<PinnedDir>,
    name: OsString,
    path: PathBuf,
    depth: usize,
    stat: EntryStat,
}

impl ExternalEntry {
    fn open(&self) -> io::Result<File> {
        let gone = || io::Error::from(ErrorKind::NotFound);
        #[cfg(test)]
        race::reached(race::Moment::Open, &self.path);
        match self.directory.open_file(&self.name) {
            Ok(file) => {
                let opened = FileIdentity::of(&file.metadata()?)?.id();
                if opened == self.stat.id {
                    Ok(file)
                } else {
                    Err(gone())
                }
            }
            Err(ReadError::NotRegularFile) => Err(gone()),
            // A swapped file is gone; any other failure is reported as it is.
            Err(ReadError::Io(kind)) => match self.directory.stat(&self.name) {
                Ok(now) if now.id == self.stat.id => Err(kind.into()),
                Ok(_) | Err(_) => Err(gone()),
            },
        }
    }

    fn enter(&self) -> io::Result<PinnedDir> {
        #[cfg(test)]
        race::reached(race::Moment::Enter, &self.path);
        let directory = self.directory.subdir(&self.name)?;
        if directory.identity()?.id() == self.stat.id {
            Ok(directory)
        } else {
            Err(ErrorKind::NotFound.into())
        }
    }
}

impl ExternalWalk {
    fn new(
        root: &Path,
        expected: FileIdentity,
        options: WalkOptions,
        withheld: Withheld,
    ) -> Result<Self> {
        let mut walk = Self {
            below_repository: !options.include_ignored && is_below_repository(root),
            options,
            withheld,
            levels: Vec::new(),
            pending: None,
            left_out: false,
        };
        let unreadable = || format!("Failed to read {}", root.display());
        match PinnedDir::open(root) {
            Ok(directory) => {
                #[cfg(test)]
                race::reached(race::Moment::Enter, root);
                ensure!(directory.identity()? == expected, replaced(root));
                walk.push(directory, root.to_path_buf())
                    .with_context(unreadable)?;
            }
            Err(error) if error.kind() == ErrorKind::NotADirectory => {
                let (parent, name) = pinned::split(root)?;
                let directory = PinnedDir::open(parent).with_context(unreadable)?;
                open_expected(directory.open_file(name), expected, root)?;
                #[cfg(test)]
                race::reached(race::Moment::Enter, root);
                let stat = directory.stat(name).with_context(unreadable)?;
                // The entry opens whatever this describes.
                ensure!(stat.id == expected.id(), replaced(root));
                walk.pending = Some(Pending::Yield(ExternalEntry {
                    directory: Arc::new(directory),
                    name: name.to_os_string(),
                    path: root.to_path_buf(),
                    depth: 0,
                    stat,
                }));
            }
            Err(error) => return Err(error).with_context(unreadable),
        }
        Ok(walk)
    }

    fn push(&mut self, directory: PinnedDir, path: PathBuf) -> io::Result<()> {
        let mut names = directory.names()?;
        names.sort_unstable();
        let above = self.levels.last().and_then(|level| level.rules.clone());
        let rules = if self.options.include_ignored {
            None
        } else {
            IgnoreRules::of(&directory, &path, &names, &self.withheld, above)
        };
        self.levels.push(Level {
            directory: Arc::new(directory),
            path,
            names: names.into_iter(),
            rules,
        });
        Ok(())
    }

    fn enter(&mut self, entry: ExternalEntry) {
        if self.levels.len() == MAX_OPEN_LEVELS {
            self.left_out = true;
            return;
        }
        let entered = entry
            .enter()
            .and_then(|directory| self.push(directory, entry.path));
        if let Err(error) = entered {
            // One folder that may not be read does not fail the whole call:
            // a home directory on macOS always holds some.
            self.left_out |= error.kind() != ErrorKind::NotFound;
        }
    }

    fn next(&mut self) -> Option<ExternalEntry> {
        match self.pending.take() {
            Some(Pending::Yield(entry)) => return Some(entry),
            Some(Pending::Enter(entry)) => self.enter(entry),
            None => {}
        }
        loop {
            // The root is the first level, and its own entries are at depth 1.
            let depth = self.levels.len();
            let level = self.levels.last_mut()?;
            let Some(name) = level.names.next() else {
                self.levels.pop();
                continue;
            };
            let path = level.path.join(&name);
            let stat = match level.directory.stat(&name) {
                Ok(stat) => stat,
                Err(error) => {
                    self.left_out |= error.kind() != ErrorKind::NotFound;
                    continue;
                }
            };
            if self.withheld.covers(&path, stat.id) {
                self.left_out = true;
                continue;
            }
            let is_dir = stat.kind == EntryKind::Directory;
            let by_rule = || {
                level.rules.as_deref().map_or(Match::None, |rules| {
                    rules.matched(&path, is_dir, self.below_repository)
                })
            };
            if is_excluded(&self.options, by_rule, &path, &name, is_dir) {
                continue;
            }
            let entry = ExternalEntry {
                directory: Arc::clone(&level.directory),
                name,
                path,
                depth,
                stat,
            };
            if is_dir && self.options.max_depth.is_none_or(|max| depth < max) {
                self.pending = Some(Pending::Enter(entry.clone()));
            }
            return Some(entry);
        }
    }
}

/// The order of the `ignore` crate: globs, ignore files, hidden names.
fn is_excluded(
    options: &WalkOptions,
    by_rule: impl FnOnce() -> Match<()>,
    path: &Path,
    name: &OsStr,
    is_dir: bool,
) -> bool {
    let by_glob = options
        .globs
        .as_ref()
        .map_or(Match::None, |globs| globs.matched(path, is_dir).map(|_| ()));
    let decided = if by_glob.is_none() {
        by_rule()
    } else {
        by_glob
    };
    match decided {
        Match::Ignore(()) => true,
        Match::Whitelist(()) => false,
        Match::None => !options.include_ignored && name.as_encoded_bytes().starts_with(b"."),
    }
}

/// The ignore files of one external folder and of the folders above it in the
/// walk.
///
/// Read here and not by the `ignore` crate, which opens them by path: that can
/// follow a link out of the folder or wait on a FIFO. Ignore files above the
/// approved folder and git's own exclude files are not read.
struct IgnoreRules {
    ignore: Gitignore,
    gitignore: Gitignore,
    is_repository: bool,
    above: Option<Arc<IgnoreRules>>,
}

const REPOSITORY_NAMES: [&str; 2] = [".git", ".jj"];

/// Whether a folder above `path` is a repository.
fn is_below_repository(path: &Path) -> bool {
    path.ancestors().skip(1).any(|folder| {
        REPOSITORY_NAMES
            .iter()
            .any(|name| folder.join(name).symlink_metadata().is_ok())
    })
}

impl IgnoreRules {
    fn of(
        directory: &PinnedDir,
        path: &Path,
        names: &[OsString],
        withheld: &Withheld,
        above: Option<Arc<Self>>,
    ) -> Option<Arc<Self>> {
        let is_here = |name: &OsStr| {
            names
                .binary_search_by(|found| found.as_os_str().cmp(name))
                .is_ok()
        };
        let load = |file: &str| {
            let name = OsStr::new(file);
            if !is_here(name) {
                return Gitignore::empty();
            }
            load_ignore_file(directory, path, name, withheld).unwrap_or_else(|reason| {
                // Not the reason's text: it can quote the file.
                tracing::debug!(path = %path.join(name).display(), reason, "an ignore file was not used");
                Gitignore::empty()
            })
        };
        let (ignore, gitignore) = (load(".ignore"), load(".gitignore"));
        let is_repository = REPOSITORY_NAMES
            .iter()
            .any(|name| is_here(OsStr::new(name)));
        if ignore.is_empty() && gitignore.is_empty() && !is_repository {
            return above;
        }
        Some(Arc::new(Self {
            ignore,
            gitignore,
            is_repository,
            above,
        }))
    }

    /// The nearest rule that matches. Any `.ignore` goes before any
    /// `.gitignore`, which counts only in a repository and up to its root.
    fn matched(&self, path: &Path, is_dir: bool, below_repository: bool) -> Match<()> {
        let levels = || std::iter::successors(Some(self), |rules| rules.above.as_deref());
        let in_repository = below_repository || levels().any(|rules| rules.is_repository);
        let mut above_repository = false;
        let gitignores = levels()
            .take_while(|rules| !std::mem::replace(&mut above_repository, rules.is_repository))
            .filter(|_| in_repository)
            .map(|rules| &rules.gitignore);
        levels()
            .map(|rules| &rules.ignore)
            .chain(gitignores)
            .map(|rules| rules.matched(path, is_dir).map(|_| ()))
            .find(|matched| !matched.is_none())
            .unwrap_or(Match::None)
    }
}

fn load_ignore_file(
    directory: &PinnedDir,
    path: &Path,
    name: &OsStr,
    withheld: &Withheld,
) -> std::result::Result<Gitignore, &'static str> {
    let file = directory.open_file(name).map_err(|error| match error {
        ReadError::NotRegularFile => "not a regular file",
        ReadError::Io(_) => "unreadable",
    })?;
    let id = file
        .metadata()
        .and_then(|metadata| FileIdentity::of(&metadata))
        .map_err(|_| "unreadable")?
        .id();
    if withheld.covers(&path.join(name), id) {
        return Err("withheld");
    }
    let mut builder = GitignoreBuilder::new(path);
    let mut invalid = 0;
    for line in BufReader::new(file.take(MAX_IGNORE_FILE_BYTES)).lines() {
        let line = line.map_err(|_| "unreadable")?;
        let line = line.trim_start_matches('\u{feff}');
        invalid += usize::from(builder.add_line(None, line).is_err());
    }
    if invalid > 0 {
        tracing::debug!(path = %path.display(), invalid, "patterns of an ignore file were not used");
    }
    builder.build().map_err(|_| "invalid")
}
