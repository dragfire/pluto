//! `search_files`: regex search across the workspace.
//!
//! The operation an agent reaches for most, and the one `bash("grep")` serves
//! worst: bash bounds each stream by dropping its *middle*, so a search with
//! many hits loses results that can never be recovered. This tool truncates
//! from the end instead and reports a cursor, so a caller that wants the rest
//! can ask for it — the same contract `read_file` uses for its windows.
//!
//! The walk is sorted, which is what makes that cursor meaningful: without a
//! deterministic order, "resume after this position" would name a place that
//! moves between calls.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use ignore::WalkBuilder;
use ignore::overrides::OverrideBuilder;
use regex::RegexBuilder;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::registry::Named;
use crate::tools::{ExecutionContext, Tool, ToolOutput};

#[derive(Deserialize, JsonSchema)]
struct SearchFilesArgs {
    /// Rust-syntax regular expression matched against each line.
    pattern: String,
    /// Glob restricting which files are searched, e.g. `**/*.rs`. Omit to
    /// search every text file that is not git-ignored.
    glob: Option<String>,
    /// Directory to search under, absolute or relative to the workspace root.
    /// Defaults to the workspace root itself.
    path: Option<String>,
    /// Match without regard to case.
    #[serde(default)]
    case_insensitive: bool,
    /// Report only the paths that contain a match, not the matching lines.
    /// Much cheaper when the question is "which files mention this".
    #[serde(default)]
    files_only: bool,
    /// Resume cursor from a truncated search: the `next_after` it reported.
    /// Prefer narrowing `pattern` or `glob` — resuming is for when you
    /// genuinely want the remaining matches.
    after: Option<String>,
}

#[derive(Debug)]
pub struct SearchFilesTool;

impl Named for SearchFilesTool {
    fn name(&self) -> &'static str {
        "search_files"
    }
}

#[async_trait]
impl Tool for SearchFilesTool {
    fn description(&self) -> &'static str {
        "Searches file contents by regular expression, honouring .gitignore. \
         Returns a JSON object: `matches` holds one `path:line:text` per hit \
         (or a bare path with files_only), alongside `files_matched`, \
         `files_searched`, and `truncated`. Results are never dropped from the \
         middle: when the output fills up it truncates at the end and reports a \
         `next_after` cursor to resume from. Prefer this over running grep \
         through bash."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(SearchFilesArgs)).unwrap()
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        _grant: crate::tools::ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args: SearchFilesArgs = serde_json::from_str(raw_args)?;
        if args.pattern.is_empty() {
            return Err(anyhow::anyhow!("pattern must not be empty").into());
        }
        let root = match &args.path {
            Some(path) => ctx.resolve_existing(path)?.into_path_buf(),
            None => ctx.workspace_root.clone(),
        };
        let output_limit = ctx.policy().max_output_bytes();
        let file_limit = ctx.policy().max_file_bytes();
        let output =
            tokio::task::spawn_blocking(move || search_files(root, args, output_limit, file_limit))
                .await
                .context("search_files worker failed")??;
        Ok(output.into())
    }
}

/// A search result: the hits themselves, plus what the search covered.
///
/// One JSON object rather than a body and a `--- summary ---` tail, matching
/// `list_directory` and `mutation_report`: a caller that has to split a string
/// on a marker to find where the data ends is parsing a private wire format,
/// and both the model and the CLI are callers. The counts are not derivable
/// from `matches` alone — a bare list cannot distinguish "no matches" from
/// "searched nothing".
#[derive(Serialize)]
struct SearchResult {
    /// `path:line:text` per hit, or a bare `path` when `files_only` is set.
    matches: Vec<String>,
    files_matched: usize,
    files_searched: usize,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_after: Option<String>,
}

/// A position in the sorted walk, used as the resume cursor.
struct Cursor {
    path: String,
    line: usize,
}

impl Cursor {
    fn parse(raw: &str) -> Result<Self> {
        let (path, line) = raw
            .rsplit_once(':')
            .context("after must be a `path:line` cursor from a previous search")?;
        Ok(Self {
            path: path.to_owned(),
            line: line
                .parse()
                .context("after must be a `path:line` cursor from a previous search")?,
        })
    }

    /// Whether `candidate` has already been reported, in sorted-walk order.
    fn covers(&self, path: &str, line: usize) -> bool {
        (path, line) <= (self.path.as_str(), self.line)
    }
}

fn search_files(
    root: PathBuf,
    args: SearchFilesArgs,
    output_limit: usize,
    file_limit: usize,
) -> Result<String> {
    let pattern = RegexBuilder::new(&args.pattern)
        .case_insensitive(args.case_insensitive)
        .build()
        .with_context(|| format!("invalid regular expression: {}", args.pattern))?;
    let resume = args.after.as_deref().map(Cursor::parse).transpose()?;

    let mut builder = WalkBuilder::new(&root);
    builder.sort_by_file_path(Path::cmp);
    if let Some(glob) = &args.glob {
        let mut overrides = OverrideBuilder::new(&root);
        overrides
            .add(glob)
            .with_context(|| format!("invalid glob: {glob}"))?;
        builder.overrides(
            overrides
                .build()
                .with_context(|| format!("invalid glob: {glob}"))?,
        );
    }

    // Reserved up front so the envelope can never be the thing that overflows
    // the budget; sized with the widest counts this search could report.
    let reserve = envelope_reserve(file_limit)?;
    let mut rendered = Vec::new();
    // Bytes the serialized `matches` array will occupy, charged per hit as its
    // *escaped* length: matched source lines routinely hold quotes, tabs, and
    // backslashes, each of which costs more inside JSON than it does raw.
    let mut rendered_bytes = 0usize;
    let mut matches = 0usize;
    let mut files_matched = 0usize;
    let mut files_searched = 0usize;
    let mut truncated = false;
    let mut next_after = None;

    'walk: for entry in builder.build() {
        let entry = entry?;
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        // Generated bundles and vendored blobs are the usual occupants of the
        // large end of a tree, and searching them is rarely what was meant.
        if entry
            .metadata()
            .is_ok_and(|data| data.len() > file_limit as u64)
        {
            continue;
        }
        let display = relative(path, &root);
        if let Some(resume) = &resume
            && resume.covers(&display, usize::MAX)
            && display != resume.path
        {
            continue;
        }
        files_searched += 1;

        let Some(hits) = file_matches(path, &pattern, args.files_only)? else {
            continue; // binary, or unreadable
        };
        if hits.is_empty() {
            continue;
        }
        let mut file_reported = false;

        for (line, text) in hits {
            if resume.as_ref().is_some_and(|at| at.covers(&display, line)) {
                continue;
            }
            let entry = if args.files_only {
                display.clone()
            } else {
                format!("{display}:{line}:{text}")
            };
            // Truncating here would put a cursor naming *this* file in the
            // envelope, so that cursor's width is charged against the budget
            // now rather than guessed at up front.
            let cursor_cost = display.len() + CURSOR_OVERHEAD;
            // The serialized hit plus the comma that will separate it.
            let cost = serde_json::to_string(&entry)?.len() + 1;
            if rendered_bytes + cost + reserve + cursor_cost > output_limit {
                truncated = true;
                next_after = Some(format!("{display}:{}", line.saturating_sub(1)));
                break 'walk;
            }
            rendered_bytes += cost;
            rendered.push(entry);
            matches += 1;
            if !file_reported {
                files_matched += 1;
                file_reported = true;
            }
            next_after = Some(format!("{display}:{line}"));
        }
    }

    // A truncation that reported nothing would hand back a cursor that resumes
    // to the same empty result forever, so it is an error rather than a loop.
    ensure!(
        !truncated || matches > 0,
        "no single match fits within the {output_limit}-byte output limit; \
         narrow the pattern or use files_only"
    );
    Ok(serde_json::to_string(&SearchResult {
        matches: rendered,
        files_matched,
        files_searched,
        truncated,
        next_after: truncated.then(|| next_after.unwrap_or_default()),
    })?)
}

/// Matching lines in `path`, or `None` when the file is not UTF-8 text.
///
/// Streamed rather than slurped, and abandoned at the first line that fails to
/// decode: a binary file costs one buffer, not its whole length.
fn file_matches(
    path: &Path,
    pattern: &regex::Regex,
    files_only: bool,
) -> Result<Option<Vec<(usize, String)>>> {
    let Ok(file) = File::open(path) else {
        return Ok(None);
    };
    let mut reader = BufReader::new(file);
    let mut raw = Vec::new();
    let mut hits = Vec::new();
    let mut line = 0usize;
    loop {
        raw.clear();
        if reader.read_until(b'\n', &mut raw)? == 0 {
            break;
        }
        line += 1;
        let Ok(text) = std::str::from_utf8(&raw) else {
            return Ok(None);
        };
        let text = text.trim_end_matches(['\n', '\r']);
        if pattern.is_match(text) {
            hits.push((line, text.to_owned()));
            if files_only {
                break;
            }
        }
    }
    Ok(Some(hits))
}

fn relative(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// Bytes a `next_after` cursor costs beyond its path: the JSON field name, the
/// `:line` suffix, and the separators.
const CURSOR_OVERHEAD: usize = 40;

/// Headroom for everything in the object that is not a match — the field
/// names, the braces, the counts — excluding the cursor, whose width depends on
/// the path it names and is charged at the point of truncation. Sized with
/// counts no search can exceed: a match needs at least a byte, so `file_limit`
/// bounds every count's decimal width.
fn envelope_reserve(file_limit: usize) -> Result<usize> {
    let widest = serde_json::to_string(&SearchResult {
        matches: Vec::new(),
        files_matched: file_limit,
        files_searched: file_limit,
        truncated: true,
        next_after: None,
    })?;
    Ok(widest.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ExecutionPolicy;
    use std::time::Duration;
    use tempfile::TempDir;

    fn workspace(output: usize) -> (TempDir, ExecutionContext) {
        let root = TempDir::new().unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        std::fs::write(
            root.path().join("src/alpha.rs"),
            "fn alpha() {}\nlet needle = 1;\n// needle again\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("src/beta.rs"),
            "fn beta() {}\nlet NEEDLE = 2;\n",
        )
        .unwrap();
        std::fs::write(root.path().join("notes.md"), "needle in prose\n").unwrap();
        let policy = ExecutionPolicy::new(Duration::from_secs(5), output, Vec::new())
            .unwrap()
            .with_max_file_bytes(1024 * 1024)
            .unwrap();
        let ctx = ExecutionContext::with_policy(root.path().to_path_buf(), policy);
        (root, ctx)
    }

    async fn search(ctx: &ExecutionContext, args: serde_json::Value) -> Result<String> {
        Ok(SearchFilesTool
            .execute(
                &args.to_string(),
                ctx,
                crate::tools::ExecutionGrant::sandboxed(),
            )
            .await
            .map(|output| output.content)?)
    }

    fn parsed(output: &str) -> serde_json::Value {
        serde_json::from_str(output).unwrap()
    }

    /// The hits as one newline-joined string, for the assertions that care
    /// about what was found rather than about the envelope.
    fn hits(output: &str) -> String {
        parsed(output)["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit.as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn summary(output: &str) -> serde_json::Value {
        let mut value = parsed(output);
        // `matches` is the list itself; its length is the count the old
        // `--- summary ---` tail carried as a field.
        let count = value["matches"].as_array().unwrap().len();
        value["matches"] = serde_json::json!(count);
        value
    }

    #[tokio::test]
    async fn reports_path_line_and_text_across_the_workspace() {
        let (_root, ctx) = workspace(4096);
        let output = search(&ctx, serde_json::json!({"pattern": "needle"}))
            .await
            .unwrap();
        // Asserted against the parsed hits, not the raw output: JSON escapes
        // whatever a matched source line happens to contain, so a substring
        // match on the wire form would be testing the encoding.
        let hits = hits(&output);
        assert!(hits.contains("src/alpha.rs:2:let needle = 1;"), "{hits}");
        assert!(hits.contains("src/alpha.rs:3:// needle again"), "{hits}");
        assert!(hits.contains("notes.md:1:needle in prose"), "{hits}");
        // Case-sensitive by default, so beta.rs's NEEDLE does not match.
        assert!(!hits.contains("beta.rs"), "{hits}");
        let summary = summary(&output);
        assert_eq!(summary["matches"], 3);
        assert_eq!(summary["files_matched"], 2);
        assert_eq!(summary["truncated"], false);
    }

    #[tokio::test]
    async fn glob_case_and_files_only_narrow_the_result() {
        let (_root, ctx) = workspace(4096);

        let scoped = search(
            &ctx,
            serde_json::json!({"pattern": "needle", "glob": "**/*.rs"}),
        )
        .await
        .unwrap();
        assert!(hits(&scoped).contains("alpha.rs"), "{scoped}");
        assert!(!hits(&scoped).contains("notes.md"), "{scoped}");

        let insensitive = search(
            &ctx,
            serde_json::json!({"pattern": "needle", "case_insensitive": true}),
        )
        .await
        .unwrap();
        assert!(hits(&insensitive).contains("beta.rs:2"), "{insensitive}");

        // files_only collapses alpha.rs's two hits to one bare path.
        let paths = search(
            &ctx,
            serde_json::json!({"pattern": "needle", "files_only": true}),
        )
        .await
        .unwrap();
        assert_eq!(hits(&paths), "notes.md\nsrc/alpha.rs");
        assert_eq!(summary(&paths)["matches"], 2);
    }

    #[tokio::test]
    async fn truncation_keeps_a_prefix_and_a_cursor_that_resumes_it() {
        let root = TempDir::new().unwrap();
        let body: String = (1..=200).map(|i| format!("needle {i}\n")).collect();
        std::fs::write(root.path().join("many.txt"), &body).unwrap();
        let policy = ExecutionPolicy::new(Duration::from_secs(5), 512, Vec::new())
            .unwrap()
            .with_max_file_bytes(1024 * 1024)
            .unwrap();
        let ctx = ExecutionContext::with_policy(root.path().to_path_buf(), policy);

        let first = search(&ctx, serde_json::json!({"pattern": "needle"}))
            .await
            .unwrap();
        let head = summary(&first);
        assert_eq!(head["truncated"], true);
        let reported = head["matches"].as_u64().unwrap();
        assert!(reported > 0 && reported < 200, "{head}");
        // Truncation drops the tail, never the middle: the first match survives.
        assert!(hits(&first).contains("many.txt:1:needle 1"), "{first}");

        // Resuming continues where it stopped, with no repeats and no gap.
        let cursor = head["next_after"].as_str().unwrap();
        let second = search(
            &ctx,
            serde_json::json!({"pattern": "needle", "after": cursor}),
        )
        .await
        .unwrap();
        let resumed_from: usize = cursor.rsplit_once(':').unwrap().1.parse().unwrap();
        assert!(
            hits(&second).contains(&format!("many.txt:{}:", resumed_from + 1)),
            "expected to resume at {}\n{second}",
            resumed_from + 1
        );
        assert!(
            !hits(&second).contains(&format!("many.txt:{resumed_from}:")),
            "{second}"
        );
    }

    #[tokio::test]
    async fn files_only_pagination_reports_each_file_once_and_counts_retained_paths() {
        let root = TempDir::new().unwrap();
        for index in 0..32 {
            std::fs::write(root.path().join(format!("file-{index:02}.txt")), "needle\n").unwrap();
        }
        let policy = ExecutionPolicy::new(Duration::from_secs(5), 256, Vec::new())
            .unwrap()
            .with_max_file_bytes(1024 * 1024)
            .unwrap();
        let ctx = ExecutionContext::with_policy(root.path().to_path_buf(), policy);

        let mut after: Option<String> = None;
        let mut reported = std::collections::BTreeSet::new();
        loop {
            let mut args = serde_json::json!({"pattern": "needle", "files_only": true});
            if let Some(cursor) = &after {
                args["after"] = serde_json::Value::String(cursor.clone());
            }
            let output = search(&ctx, args).await.unwrap();
            let result = parsed(&output);
            let page = result["matches"].as_array().unwrap();
            assert_eq!(
                result["files_matched"].as_u64().unwrap() as usize,
                page.len(),
                "files_matched must describe paths retained in this page: {output}"
            );
            for path in page {
                assert!(
                    reported.insert(path.as_str().unwrap().to_owned()),
                    "files_only re-reported a path: {output}"
                );
            }
            if !result["truncated"].as_bool().unwrap() {
                break;
            }
            after = Some(result["next_after"].as_str().unwrap().to_owned());
        }
        assert_eq!(reported.len(), 32);
    }

    #[tokio::test]
    async fn binary_files_are_skipped_and_a_bad_pattern_is_rejected() {
        let (root, ctx) = workspace(4096);
        std::fs::write(root.path().join("blob.bin"), [0xff, 0xfe, b'x']).unwrap();
        let output = search(&ctx, serde_json::json!({"pattern": "x"}))
            .await
            .unwrap();
        assert!(!output.contains("blob.bin"), "{output}");

        let error = search(&ctx, serde_json::json!({"pattern": "unclosed("}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid regular expression"), "{error}");
    }
}
