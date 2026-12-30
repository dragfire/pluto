//! `list_directory`: a sorted, depth-bounded view of a directory.
//!
//! Without it "what is in here" has to go through `bash("ls -la")`, which
//! costs a turn per directory, never
//! collapses in the transcript (a shell command's *command* is the thing worth
//! reading, so `bash` calls deliberately do not group), and returns a listing
//! padded with permissions and timestamps nobody asked for.
//!
//! Two things it does that a shell loop does not: it honours `.gitignore`, so
//! a listing of a Rust workspace is not four thousand lines of `target/`, and
//! it takes a `max_depth`, so the eight-directory sweep that opens most
//! sessions is one call rather than eight.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use ignore::WalkBuilder;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::registry::Named;
use crate::tools::external::{PathAccess, PathArgument, external_requirement};
use crate::tools::{ExecutionContext, ExecutionRequirement, Tool, ToolOutput, schema_json};

/// Depth ceiling. Beyond this a listing stops being a listing — it is a
/// `search_files` query with no pattern, at the price of the whole tree.
const MAX_DEPTH: usize = 8;

#[derive(Deserialize, JsonSchema)]
struct ListDirectoryArgs {
    /// Directory to list. Absolute, or relative to the workspace root. Omit to
    /// list the workspace root itself.
    absolute_path: Option<String>,
    /// How many levels to descend: 1 lists this directory's own entries, 2
    /// includes their children, and so on, up to 8. Prefer one deeper call
    /// over several shallow ones.
    #[schemars(range(min = 1, max = MAX_DEPTH))]
    max_depth: Option<usize>,
    /// Include entries that are git-ignored or dot-prefixed. Off by default —
    /// `target/`, `node_modules/`, and `.git/` are the bulk of most trees and
    /// almost never the thing being looked for.
    #[serde(default)]
    include_ignored: bool,
}

impl ListDirectoryArgs {
    fn parse(raw_args: &str) -> crate::tools::Result<Self> {
        let args: Self = serde_json::from_str(raw_args)?;
        if args.depth() == 0 {
            return Err(anyhow::anyhow!("max_depth must be at least 1").into());
        }
        if args.depth() > MAX_DEPTH {
            return Err(anyhow::anyhow!("max_depth must not exceed {MAX_DEPTH}").into());
        }
        Ok(args)
    }

    fn depth(&self) -> usize {
        self.max_depth.unwrap_or(1)
    }

    /// An omitted path is checked like any other: the workspace may itself be
    /// inside a protected root.
    fn path(&self) -> &str {
        self.absolute_path.as_deref().unwrap_or(".")
    }
}

#[derive(Debug)]
pub struct ListDirectoryTool;

impl Named for ListDirectoryTool {
    fn name(&self) -> &'static str {
        "list_directory"
    }
}

#[async_trait]
impl Tool for ListDirectoryTool {
    fn description(&self) -> &'static str {
        "Lists directory entries, sorted, honouring .gitignore. Returns a JSON \
         object: `entries` holds one string per entry — directories end in `/`, \
         files carry their size in bytes — alongside `directories`, `files`, \
         and `truncated`. Use max_depth to see a whole subtree in one call \
         rather than descending one level per turn. Prefer this over running ls \
         through bash."
    }

    fn schema(&self) -> serde_json::Value {
        schema_json::<ListDirectoryArgs>()
    }

    fn execution_requirement(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
    ) -> crate::tools::Result<ExecutionRequirement> {
        external_requirement(ctx, PathAccess::Read, || {
            let args = ListDirectoryArgs::parse(raw_args)?;
            Ok(vec![(
                PathArgument::Named("absolute_path"),
                args.path().to_string(),
            )])
        })
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        grant: crate::tools::ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        grant.refuse_external()?;
        let args = ListDirectoryArgs::parse(raw_args)?;
        let depth = args.depth();
        let root = ctx.resolve_configured_read_target(args.path())?;
        let workspace_root = ctx.workspace_root().to_path_buf();
        let protected_roots = ctx.protected_roots().to_vec();
        let output_limit = ctx.policy().max_output_bytes();
        let output = tokio::task::spawn_blocking(move || {
            list_directory(
                root,
                args,
                depth,
                output_limit,
                workspace_root,
                protected_roots,
            )
        })
        .await
        .context("list_directory worker failed")??;
        Ok(output.into())
    }
}

/// A directory listing: the entries themselves, plus what the walk covered.
///
/// One JSON object rather than a body and a `--- summary ---` tail, for the
/// same reason `mutation_report` is one: a caller that has to split a string on
/// a marker to find where the data ends is parsing a private wire format, and
/// both the model and the CLI are callers. The counts are not derivable from
/// `entries` alone — a bare list cannot distinguish an empty directory from one
/// whose entries were all filtered, or a complete listing from a truncated one.
#[derive(Serialize)]
struct Listing {
    entries: Vec<String>,
    directories: usize,
    files: usize,
    truncated: bool,
}

fn list_directory(
    root: PathBuf,
    args: ListDirectoryArgs,
    depth: usize,
    output_limit: usize,
    workspace_root: PathBuf,
    protected_roots: Vec<PathBuf>,
) -> Result<String> {
    ensure!(
        root.is_dir(),
        "list_directory supports directories only; {} is not one",
        root.display()
    );

    let mut builder = WalkBuilder::new(&root);
    builder.sort_by_file_path(Path::cmp);
    builder.max_depth(Some(depth));
    if args.include_ignored {
        builder.standard_filters(false);
    } else {
        builder.hidden(true);
    }
    builder.filter_entry(move |entry| {
        !protected_roots
            .iter()
            .any(|root| entry.path().starts_with(root))
    });

    let reserve = envelope_reserve()?;
    let mut entries = Vec::new();
    // Bytes the serialized `entries` array will occupy, charged per entry as
    // its *escaped* length: a path holding a tab or a quote costs more inside
    // JSON than it does raw, and the budget is on the output the caller gets.
    let mut entry_bytes = 0usize;
    let mut directories = 0usize;
    let mut files = 0usize;
    let mut truncated = false;

    for entry in builder.build() {
        let entry = entry?;
        // The walk yields the root itself at depth 0, which is the thing being
        // listed rather than an entry in it.
        if entry.depth() == 0 {
            continue;
        }
        let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
        let display = relative(entry.path(), &root, &workspace_root);
        let line = if is_dir {
            format!("{display}/")
        } else {
            // A missing size is not worth failing a listing over: the entry
            // exists, which is what was asked. It reads as `-` rather than 0,
            // so an unreadable file is never mistaken for an empty one.
            match entry.metadata() {
                Ok(data) => format!("{display}\t{}", data.len()),
                Err(_) => format!("{display}\t-"),
            }
        };
        // The serialized entry plus the comma that will separate it.
        let cost = serde_json::to_string(&line)?.len() + 1;
        if entry_bytes + cost + reserve > output_limit {
            truncated = true;
            break;
        }
        entry_bytes += cost;
        entries.push(line);
        if is_dir {
            directories += 1;
        } else {
            files += 1;
        }
    }

    // A truncation that reported nothing hands back a listing the caller cannot
    // act on or narrow, so it is an error rather than an empty result.
    ensure!(
        !truncated || directories + files > 0,
        "no entry fits within the {output_limit}-byte output limit"
    );
    Ok(serde_json::to_string(&Listing {
        entries,
        directories,
        files,
        truncated,
    })?)
}

fn relative(path: &Path, root: &Path, workspace_root: &Path) -> String {
    if root.starts_with(workspace_root) {
        path.strip_prefix(root)
            .unwrap_or(path)
            .display()
            .to_string()
    } else {
        path.display().to_string()
    }
}

/// Headroom for everything in the object that is not an entry — the field
/// names, the braces, the counts — reserved before the walk so it can never be
/// the thing that overflows the budget. `usize::MAX` bounds every count's
/// decimal width, which is what makes this an upper bound rather than an
/// estimate.
fn envelope_reserve() -> Result<usize> {
    let widest = serde_json::to_string(&Listing {
        entries: Vec::new(),
        directories: usize::MAX,
        files: usize::MAX,
        truncated: true,
    })?;
    Ok(widest.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fs::tests::{context, execute};
    use std::fs;

    /// Builds a small tree: two source dirs, a nested file, and the two things
    /// a default listing must hide.
    fn tree(root: &Path) {
        fs::create_dir_all(root.join("src/ui")).unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
        fs::write(root.join(".gitignore"), "target\n").unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(root.join("src/ui/view.rs"), "// view\n").unwrap();
        fs::write(root.join("target/debug/blob"), "x".repeat(4096)).unwrap();
    }

    fn parsed(output: &str) -> serde_json::Value {
        serde_json::from_str(output).unwrap()
    }

    /// The entries as one newline-joined string, for the assertions that care
    /// about order and formatting rather than about the envelope.
    fn body(output: &str) -> String {
        parsed(output)["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry.as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn summary(output: &str) -> serde_json::Value {
        let mut value = parsed(output);
        // `entries` is the list itself; its length is the count.
        let count = value["entries"].as_array().unwrap().len();
        value["entries"] = serde_json::json!(count);
        value
    }

    #[tokio::test]
    async fn a_default_listing_is_one_level_sorted_and_free_of_noise() {
        let (root, ctx) = context(4096, 4096);
        tree(root.path());
        let output = execute(&ListDirectoryTool, serde_json::json!({}), &ctx)
            .await
            .unwrap();

        // Directories are marked, files carry their size, order is the walk's.
        assert_eq!(body(&output), "Cargo.toml\t10\nsrc/");

        // `.git` is hidden, `target/` is git-ignored, and neither costs the
        // caller a line — this is the whole difference from `ls -la`.
        assert!(!output.contains(".git"), "{output}");
        assert!(!output.contains("target"), "{output}");

        // Depth 1 stops at `src/` rather than descending into it.
        assert!(!output.contains("main.rs"), "{output}");
        assert_eq!(summary(&output)["entries"], 2);
        assert_eq!(summary(&output)["truncated"], false);
    }

    /// The bound is enforced in `execute` and stated in prose for the model;
    /// without this it is absent from the one form a schema consumer reads.
    #[test]
    fn the_advertised_max_depth_carries_the_range_execute_enforces() {
        let schema = ListDirectoryTool.schema();
        let max_depth = &schema["properties"]["max_depth"];

        assert_eq!(
            max_depth["type"],
            serde_json::json!(["integer", "null"]),
            "{max_depth}"
        );
        assert_eq!(max_depth["minimum"], serde_json::json!(1), "{max_depth}");
        assert_eq!(
            max_depth["maximum"],
            serde_json::json!(MAX_DEPTH),
            "{max_depth}"
        );

        let required = schema["required"].as_array();
        assert!(
            required.is_none_or(|fields| !fields.iter().any(|field| field == "max_depth")),
            "{schema}"
        );
    }

    /// The point of the parameter: the eight-directory sweep that opens a
    /// session is one call, not one call per level.
    #[tokio::test]
    async fn max_depth_descends_and_is_bounded_at_both_ends() {
        let (root, ctx) = context(4096, 4096);
        tree(root.path());
        let list =
            |args: serde_json::Value| async { execute(&ListDirectoryTool, args, &ctx).await };

        let deep = list(serde_json::json!({"max_depth": 3})).await.unwrap();
        assert_eq!(
            body(&deep),
            "Cargo.toml\t10\nsrc/\nsrc/main.rs\t13\nsrc/ui/\nsrc/ui/view.rs\t8"
        );
        assert_eq!(summary(&deep)["directories"], 2);
        assert_eq!(summary(&deep)["files"], 3);

        // 9 and 8, not just 99: `99` fails under `> MAX_DEPTH` and
        // `>= MAX_DEPTH` alike, so it pins neither edge.
        for (depth, expected) in [
            (0, "at least 1"),
            (9, "must not exceed 8"),
            (99, "must not exceed 8"),
        ] {
            let error = list(serde_json::json!({"max_depth": depth}))
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
        }

        let at_ceiling = list(serde_json::json!({"max_depth": MAX_DEPTH}))
            .await
            .unwrap();
        assert_eq!(body(&at_ceiling), body(&deep));
    }

    #[tokio::test]
    async fn include_ignored_is_the_opt_in_to_hidden_and_git_ignored_entries() {
        let (root, ctx) = context(4096, 4096);
        tree(root.path());
        let output = execute(
            &ListDirectoryTool,
            serde_json::json!({"include_ignored": true}),
            &ctx,
        )
        .await
        .unwrap();
        // Asserted against the parsed entries, not the raw output: JSON escapes
        // the tab a file entry carries, so a substring match on the wire form
        // would be testing the encoding rather than the listing.
        let entries: Vec<String> = body(&output).lines().map(str::to_owned).collect();
        assert!(entries.iter().any(|entry| entry == ".git/"), "{entries:?}");
        assert!(
            entries
                .iter()
                .any(|entry| entry.starts_with(".gitignore\t")),
            "{entries:?}"
        );
        assert!(
            entries.iter().any(|entry| entry == "target/"),
            "{entries:?}"
        );
    }

    #[tokio::test]
    async fn a_subdirectory_is_listed_relative_to_itself() {
        let (root, ctx) = context(4096, 4096);
        tree(root.path());
        let output = execute(
            &ListDirectoryTool,
            serde_json::json!({"absolute_path": "src", "max_depth": 2}),
            &ctx,
        )
        .await
        .unwrap();
        // Paths are relative to the directory asked about, not the workspace,
        // so nothing has to be re-rooted before it can be read.
        assert_eq!(body(&output), "main.rs\t13\nui/\nui/view.rs\t8");
    }

    #[tokio::test]
    async fn an_overflowing_listing_truncates_and_says_so() {
        let (root, ctx) = context(256, 4096);
        fs::create_dir(root.path().join("many")).unwrap();
        for index in 0..200 {
            fs::write(
                root.path().join("many").join(format!("file{index:03}")),
                "x",
            )
            .unwrap();
        }
        let output = execute(
            &ListDirectoryTool,
            serde_json::json!({"absolute_path": "many"}),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(summary(&output)["truncated"], true);
        // The summary is reserved up front, so it survives the truncation that
        // has to report it.
        assert!(output.len() <= 256, "{}", output.len());
        assert!(summary(&output)["entries"].as_u64().unwrap() > 0);
    }

    #[tokio::test]
    async fn listing_rejects_a_file_and_a_path_outside_the_workspace() {
        let (root, ctx) = context(4096, 4096);
        tree(root.path());
        let error = execute(
            &ListDirectoryTool,
            serde_json::json!({"absolute_path": "Cargo.toml"}),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("directories only"), "{error}");

        assert!(
            execute(
                &ListDirectoryTool,
                serde_json::json!({"absolute_path": "/etc"}),
                &ctx
            )
            .await
            .is_err()
        );
    }
}
