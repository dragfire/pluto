//! Agent skills found on disk. A skill is text: discovering it grants no
//! permission, read root, or tool.

mod file;
mod frontmatter;
mod load;
mod manifest;
mod prompt;
#[cfg(test)]
pub(crate) mod runner_tests;
#[cfg(test)]
mod tests;

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use thiserror::Error;

use crate::access::lies_in_any;

pub(crate) use load::{LoadedSkills, SkillRoots, load};
pub(crate) use prompt::catalog_block;

pub const LOAD_SKILL_TOOL_NAME: &str = "load_skill";
pub const READ_SKILL_FILE_TOOL_NAME: &str = "read_skill_file";
/// The tools registered only when the catalog holds a skill.
pub const SKILL_TOOL_NAMES: [&str; 2] = [LOAD_SKILL_TOOL_NAME, READ_SKILL_FILE_TOOL_NAME];

const MAX_NAME_BYTES: usize = 64;
const MAX_SKILL_FILE_BYTES: usize = 128 * 1024;
/// Bounds what aliases and deep nesting can cost the YAML parser.
const MAX_FRONTMATTER_BYTES: usize = 16 * 1024;
const MAX_DESCRIPTION_BYTES: usize = 1024;
const MAX_TOTAL_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_SKILLS: usize = 256;
/// Entries read from one source directory.
const MAX_SOURCE_ENTRIES: usize = 1000;
const MAX_MANIFEST_WALK_ENTRIES: usize = 2000;
const MAX_MANIFEST_FILES: usize = 200;
const MAX_MANIFEST_BYTES: usize = 32 * 1024;

/// 1 to 64 of `a-z`, `0-9`, and `-`, starting and ending with a letter or
/// digit, with no two hyphens together.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SkillName(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("not 1 to 64 lowercase letters, digits, and single inner hyphens")]
pub struct InvalidSkillName;

impl FromStr for SkillName {
    type Err = InvalidSkillName;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        let valid = (1..=MAX_NAME_BYTES).contains(&name.len())
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            && !name.starts_with('-')
            && !name.ends_with('-')
            && !name.contains("--");
        if valid {
            Ok(Self(name.to_string()))
        } else {
            Err(InvalidSkillName)
        }
    }
}

impl SkillName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for SkillName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SkillName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Which kind of directory a skill came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillSource {
    Workspace,
    ExtraRoot,
    PlutoHome,
    Home,
}

impl SkillSource {
    /// The name shown to the model.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::ExtraRoot => "extra_root",
            Self::PlutoHome => "pluto_home",
            Self::Home => "home",
        }
    }
}

/// One skill as it was when the runtime was built. Nothing is read from disk
/// again to describe it.
#[derive(Debug)]
pub struct SkillEntry {
    name: SkillName,
    description: String,
    source: SkillSource,
    root: PathBuf,
    body: String,
    body_line: usize,
    manifest: String,
    /// The protected directory this skill's source may be read from.
    allowed: Option<PathBuf>,
}

impl SkillEntry {
    pub fn name(&self) -> &SkillName {
        &self.name
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    pub fn source(&self) -> SkillSource {
        self.source
    }

    /// The canonical skill directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The text after the frontmatter, trimmed.
    pub fn body(&self) -> &str {
        &self.body
    }

    /// The line of `SKILL.md`, counted from 1, on which [`Self::body`] starts.
    pub fn body_line(&self) -> usize {
        self.body_line
    }

    /// The other files below the skill directory, one relative path a line.
    pub fn manifest(&self) -> &str {
        &self.manifest
    }
}

#[derive(Debug, Default)]
pub struct SkillCatalog {
    entries: BTreeMap<SkillName, SkillEntry>,
}

impl SkillCatalog {
    pub fn get(&self, name: &str) -> Option<&SkillEntry> {
        self.entries.get(name)
    }

    /// Every skill, in name order.
    pub fn entries(&self) -> impl Iterator<Item = &SkillEntry> {
        self.entries.values()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Up to five names that `name` may have been meant to be, nearest first.
    pub fn close_names(&self, name: &str) -> impl Iterator<Item = &SkillName> {
        let limit = (name.len() / 3).max(2);
        let mut close: Vec<(usize, &SkillName)> = self
            .entries
            .keys()
            .filter_map(|candidate| {
                let distance = edit_distance(name, candidate.as_str());
                let contains = candidate.as_str().contains(name) || name.contains(&candidate.0);
                (distance <= limit || contains).then_some((distance, candidate))
            })
            .collect();
        close.sort();
        close.into_iter().take(5).map(|(_, candidate)| candidate)
    }
}

/// Levenshtein distance. Skill names are ASCII.
fn edit_distance(left: &str, right: &str) -> usize {
    let mut row: Vec<usize> = (0..=right.len()).collect();
    for (i, a) in left.bytes().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, b) in right.bytes().enumerate() {
            let substitution = diagonal + usize::from(a != b);
            diagonal = row[j + 1];
            row[j + 1] = substitution.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[right.len()]
}

/// Whether `path` is in a protected root and not under the one exception to it.
///
/// A root is meant under every name, but the exception only under its own: a
/// link there can lead into another protected root.
fn is_refused(path: &Path, protected: &[PathBuf], allowed: Option<&Path>) -> bool {
    lies_in_any(path, protected) && !allowed.is_some_and(|allowed| path.starts_with(allowed))
}

/// Why something that looks like a skill is not in the catalog. No variant
/// carries file content.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SkillFailureKind {
    #[error("resolves outside its directory")]
    OutsideRoot,
    #[error("resolves inside a protected path")]
    Protected,
    #[error("not a directory")]
    NotADirectory,
    #[error("not a regular file")]
    NotRegularFile,
    #[error("could not be read: {0}")]
    Unreadable(ErrorKind),
    #[error("longer than the {limit}-byte limit")]
    TooLarge { limit: usize },
    #[error("not valid UTF-8")]
    NotUtf8,
    #[error("does not start with a --- frontmatter block")]
    NoFrontmatter,
    #[error("the frontmatter has no closing ---")]
    UnterminatedFrontmatter,
    #[error("the frontmatter is longer than the {limit}-byte limit")]
    FrontmatterTooLarge { limit: usize },
    #[error("the frontmatter is not valid YAML{}", at_line(.line))]
    InvalidYaml { line: Option<usize> },
    #[error("`{key}` has the wrong type")]
    WrongType { key: &'static str },
    #[error("the description is missing or empty")]
    MissingDescription,
    #[error("the description is longer than {limit} bytes")]
    DescriptionTooLong { limit: usize },
    #[error("the name is {0}")]
    InvalidName(#[from] InvalidSkillName),
    #[error("nothing follows the frontmatter")]
    EmptyBody,
    #[error("omitted: the {limit}-byte limit on all skill text was reached")]
    BodyBudget { limit: usize },
    #[error("only {limit} of its entries were searched for skills")]
    TooManyEntries { limit: usize },
    #[error("the {limit}-skill limit was reached, so this and later skills are not loaded")]
    TooManySkills { limit: usize },
    #[error("the name '{name}' is already taken by {}", .winner.display())]
    Shadowed { name: SkillName, winner: PathBuf },
    #[error("the skill loader did not finish")]
    LoaderFailed,
}

fn at_line(line: &Option<usize>) -> String {
    line.map(|line| format!(" (line {line})"))
        .unwrap_or_default()
}

impl SkillFailureKind {
    /// What became of the path, as the first words of a warning.
    pub(crate) fn outcome(&self) -> &'static str {
        match self {
            Self::TooManyEntries { .. } => "cut",
            Self::OutsideRoot
            | Self::Protected
            | Self::NotADirectory
            | Self::NotRegularFile
            | Self::Unreadable(_)
            | Self::TooLarge { .. }
            | Self::NotUtf8
            | Self::NoFrontmatter
            | Self::UnterminatedFrontmatter
            | Self::FrontmatterTooLarge { .. }
            | Self::InvalidYaml { .. }
            | Self::WrongType { .. }
            | Self::MissingDescription
            | Self::DescriptionTooLong { .. }
            | Self::InvalidName(_)
            | Self::EmptyBody
            | Self::BodyBudget { .. }
            | Self::TooManySkills { .. }
            | Self::Shadowed { .. }
            | Self::LoaderFailed => "skipped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillFailure {
    pub path: PathBuf,
    pub kind: SkillFailureKind,
}

impl fmt::Display for SkillFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.kind)
    }
}
