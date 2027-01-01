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

use std::cmp::Ordering;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, MmapChoice, Searcher, SearcherBuilder, Sink, SinkMatch};
use ignore::overrides::OverrideBuilder;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::registry::Named;
use crate::tools::external::{PathAccess, PathArgument, external_requirement};
use crate::tools::reach::ReadTarget;
use crate::tools::walk::{LEFT_OUT_NOTE, WalkOptions};
use crate::tools::{ExecutionContext, ExecutionRequirement, Tool, ToolOutput, schema_json};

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
    /// Treat the pattern as literal text instead of a regular expression.
    #[serde(default)]
    fixed_strings: bool,
    /// Require matches to begin and end at word boundaries.
    #[serde(default)]
    word_regexp: bool,
    /// Report only the paths that contain a match, not the matching lines.
    /// Much cheaper when the question is "which files mention this".
    #[serde(default)]
    files_only: bool,
    /// Resume cursor from a truncated search: the `next_after` it reported.
    /// Prefer narrowing `pattern` or `glob` — resuming is for when you
    /// genuinely want the remaining matches.
    after: Option<String>,
}

impl SearchFilesArgs {
    fn parse(raw_args: &str) -> crate::tools::Result<Self> {
        let args: Self = serde_json::from_str(raw_args)?;
        if args.pattern.is_empty() {
            return Err(anyhow::anyhow!("pattern must not be empty").into());
        }
        Ok(args)
    }

    /// An omitted path is checked like any other: the workspace may itself be
    /// inside a protected root.
    fn path(&self) -> &str {
        self.path.as_deref().unwrap_or(".")
    }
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
         `files_searched`, `binary_files_skipped`, and `truncated`. A file detected \
         as binary before output truncation contributes no hits; truncation can stop \
         before a later binary marker is observed. Results are never dropped from \
         the middle: when the output fills up it truncates at the end and reports \
         a `next_after` cursor to resume from. Prefer this over running grep through \
         bash."
    }

    fn schema(&self) -> serde_json::Value {
        schema_json::<SearchFilesArgs>()
    }

    fn execution_requirement(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
    ) -> crate::tools::Result<ExecutionRequirement> {
        external_requirement(ctx, || {
            let args = SearchFilesArgs::parse(raw_args)?;
            let path = (PathArgument::Named("path"), args.path().to_string());
            Ok((PathAccess::ReadTree, vec![path]))
        })
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        grant: crate::tools::ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args = SearchFilesArgs::parse(raw_args)?;
        let target = grant.into_file_authority().read_target(
            ctx,
            PathArgument::Named("path"),
            args.path(),
        )?;
        let workspace_root = ctx.workspace_root().to_path_buf();
        let output_limit = ctx.policy().max_output_bytes();
        let file_limit = ctx.policy().max_file_bytes();
        let output = tokio::task::spawn_blocking(move || {
            search_files(&target, args, output_limit, file_limit, workspace_root)
        })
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
    /// Regular-file candidates attempted, including open failures and files
    /// where matching stopped because they were detected as binary or output
    /// filled.
    files_searched: usize,
    /// Files abandoned after ripgrep detected a NUL byte. Any hits retained
    /// from such a file are rolled back before this count is incremented. A
    /// NUL beyond the output-truncation point is deliberately not observed.
    binary_files_skipped: usize,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_after: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    left_out: Option<&'static str>,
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
    ///
    /// Compared the way the walk is sorted — `Path::cmp`, which is
    /// component-wise — and not as strings. The two disagree wherever a
    /// separator meets a character below it in byte order: the walk yields
    /// `a/hits` before `a.txt` because `a` sorts before `a.txt`, while as
    /// strings `a.txt` sorts before `a/hits` (`.` is 0x2E, `/` is 0x2F). A
    /// cursor at `a/hits` then reads `a.txt` as already reported and the page
    /// after it silently omits the file.
    fn covers(&self, path: &str, line: usize) -> bool {
        match Path::new(path).cmp(Path::new(&self.path)) {
            Ordering::Less => true,
            Ordering::Greater => false,
            Ordering::Equal => line <= self.line,
        }
    }
}

fn search_files(
    target: &ReadTarget,
    args: SearchFilesArgs,
    output_limit: usize,
    file_limit: usize,
    workspace_root: PathBuf,
) -> Result<String> {
    let root = target.as_path();
    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(args.case_insensitive)
        .fixed_strings(args.fixed_strings)
        .word(args.word_regexp)
        .line_terminator(Some(b'\n'))
        .build(&args.pattern)
        .with_context(|| format!("invalid regular expression: {}", args.pattern))?;
    let resume = args.after.as_deref().map(Cursor::parse).transpose()?;

    let globs = args
        .glob
        .as_ref()
        .map(|glob| {
            OverrideBuilder::new(root)
                .add(glob)
                .and_then(|globs| globs.build())
                .with_context(|| format!("invalid glob: {glob}"))
        })
        .transpose()?;
    let mut walk = target.walk(WalkOptions {
        max_depth: None,
        include_ignored: false,
        globs,
    })?;

    // Reserved up front so the envelope can never be the thing that overflows
    // the budget; sized with the widest counts this search could report.
    let reserve = envelope_reserve(file_limit, target.may_leave_out())?;
    let mut accumulator = SearchAccumulator::new(output_limit, reserve, resume.as_ref());
    let mut files_searched = 0usize;
    let mut searcher = SearcherBuilder::new()
        .line_number(true)
        .binary_detection(BinaryDetection::quit(b'\x00'))
        // Repository searches overwhelmingly touch many small files. Buffered
        // reads avoid mmap setup overhead and, unlike file-backed maps, remain
        // safe when another process truncates a file during the search.
        .memory_map(MmapChoice::never())
        .build();

    'walk: for entry in walk.by_ref() {
        let entry = entry?;
        if !entry.is_file() {
            continue;
        }
        let path = entry.path();
        // Generated bundles and vendored blobs are the usual occupants of the
        // large end of a tree, and searching them is rarely what was meant.
        if entry.size().is_some_and(|size| size > file_limit as u64) {
            continue;
        }
        let display = relative(path, root, &workspace_root);
        if let Some(resume) = &resume
            && resume.covers(&display, usize::MAX)
            && display != resume.path
        {
            continue;
        }
        files_searched += 1;

        let mut sink = MatchSink::new(&display, args.files_only, &mut accumulator);
        let searched = entry
            .open()
            .and_then(|file| searcher.search_file(&matcher, &file, &mut sink));
        if let Err(error) = searched {
            match error.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => {
                    sink.rollback_file();
                    tracing::warn!(path = %path.display(), %error, "search skipped an unreadable file");
                    continue;
                }
                _ => {
                    return Err(error)
                        .with_context(|| format!("failed to search {}", path.display()));
                }
            }
        }
        if accumulator.truncated {
            break 'walk;
        }
    }

    // A truncation that reported nothing would hand back a cursor that resumes
    // to the same empty result forever, so it is an error rather than a loop.
    ensure!(
        !accumulator.truncated || !accumulator.rendered.is_empty(),
        "no single match fits within the {output_limit}-byte output limit; \
         narrow the pattern or use files_only"
    );
    Ok(serde_json::to_string(&SearchResult {
        matches: accumulator.rendered,
        files_matched: accumulator.files_matched,
        files_searched,
        binary_files_skipped: accumulator.binary_files_skipped,
        truncated: accumulator.truncated,
        next_after: accumulator.next_after,
        left_out: walk.left_out().then_some(LEFT_OUT_NOTE),
    })?)
}

/// Direct synchronous entry point for the Criterion target. Keeping this
/// always available ensures the ordinary `--all-targets` gate compiles the
/// benchmark; `doc(hidden)` avoids presenting it as a supported tool API.
#[doc(hidden)]
pub fn benchmark_search_files(
    root: impl Into<PathBuf>,
    pattern: impl Into<String>,
    output_limit: usize,
    file_limit: usize,
) -> Result<String> {
    let root: PathBuf = root.into();
    let workspace_root = root.clone();
    search_files(
        &ReadTarget::for_benchmark(root),
        SearchFilesArgs {
            pattern: pattern.into(),
            glob: None,
            path: None,
            case_insensitive: false,
            fixed_strings: false,
            word_regexp: false,
            files_only: false,
            after: None,
        },
        output_limit,
        file_limit,
        workspace_root,
    )
}

/// Search-wide output accounting shared by each per-file ripgrep sink.
///
/// Charging and retaining a match happen in the callback so a dense file is
/// abandoned as soon as the response is full. The previous scanner collected
/// every matching line in a file before it checked this budget.
struct SearchAccumulator<'a> {
    output_limit: usize,
    reserve: usize,
    resume: Option<&'a Cursor>,
    rendered: Vec<String>,
    rendered_bytes: usize,
    files_matched: usize,
    binary_files_skipped: usize,
    truncated: bool,
    next_after: Option<String>,
}

impl<'a> SearchAccumulator<'a> {
    fn new(output_limit: usize, reserve: usize, resume: Option<&'a Cursor>) -> Self {
        Self {
            output_limit,
            reserve,
            resume,
            rendered: Vec::new(),
            rendered_bytes: 0,
            files_matched: 0,
            binary_files_skipped: 0,
            truncated: false,
            next_after: None,
        }
    }

    fn push(&mut self, path: &str, line: usize, text: &[u8], files_only: bool) -> bool {
        if self.resume.is_some_and(|cursor| cursor.covers(path, line)) {
            return true;
        }
        let entry = if files_only {
            path.to_owned()
        } else {
            let text = String::from_utf8_lossy(trim_line_terminator(text));
            format!("{path}:{line}:{text}")
        };
        let cursor_cost = path.len() + CURSOR_OVERHEAD;
        let cost = json_string_len(&entry) + 1;
        if self.rendered_bytes + cost + self.reserve + cursor_cost > self.output_limit {
            self.truncated = true;
            self.next_after = Some(format!("{path}:{}", line.saturating_sub(1)));
            return false;
        }
        self.rendered_bytes += cost;
        self.rendered.push(entry);
        !files_only
    }
}

#[derive(Clone, Copy)]
struct FileCheckpoint {
    rendered_len: usize,
    rendered_bytes: usize,
    files_matched: usize,
}

struct MatchSink<'a, 'cursor> {
    path: &'a str,
    files_only: bool,
    file_reported: bool,
    binary_reported: bool,
    checkpoint: FileCheckpoint,
    accumulator: &'a mut SearchAccumulator<'cursor>,
}

impl<'a, 'cursor> MatchSink<'a, 'cursor> {
    fn new(
        path: &'a str,
        files_only: bool,
        accumulator: &'a mut SearchAccumulator<'cursor>,
    ) -> Self {
        let checkpoint = FileCheckpoint {
            rendered_len: accumulator.rendered.len(),
            rendered_bytes: accumulator.rendered_bytes,
            files_matched: accumulator.files_matched,
        };
        Self {
            path,
            files_only,
            file_reported: false,
            binary_reported: false,
            checkpoint,
            accumulator,
        }
    }

    fn rollback_file(&mut self) {
        self.accumulator
            .rendered
            .truncate(self.checkpoint.rendered_len);
        self.accumulator.rendered_bytes = self.checkpoint.rendered_bytes;
        self.accumulator.files_matched = self.checkpoint.files_matched;
        self.file_reported = false;
    }
}

impl Sink for MatchSink<'_, '_> {
    type Error = io::Error;

    fn matched(&mut self, _searcher: &Searcher, matched: &SinkMatch<'_>) -> io::Result<bool> {
        let line = usize::try_from(
            matched
                .line_number()
                .ok_or_else(|| io::Error::other("searcher did not report a line number"))?,
        )
        .map_err(|error| {
            io::Error::other(format!("search result line number is too large: {error}"))
        })?;
        let before = self.accumulator.rendered.len();
        let keep_searching =
            self.accumulator
                .push(self.path, line, matched.bytes(), self.files_only);
        if !self.file_reported && self.accumulator.rendered.len() > before {
            self.accumulator.files_matched += 1;
            self.file_reported = true;
        }
        Ok(keep_searching)
    }

    fn binary_data(&mut self, _searcher: &Searcher, _binary_byte_offset: u64) -> io::Result<bool> {
        if !self.binary_reported {
            self.rollback_file();
            self.accumulator.binary_files_skipped += 1;
            self.binary_reported = true;
        }
        Ok(false)
    }
}

/// Length of a `str` serialized as one JSON string, including its quotes.
fn json_string_len(value: &str) -> usize {
    2 + value
        .chars()
        .map(|character| match character {
            '"' | '\\' | '\u{08}' | '\u{0C}' | '\n' | '\r' | '\t' => 2,
            '\u{00}'..='\u{1F}' => 6,
            _ => character.len_utf8(),
        })
        .sum::<usize>()
}

fn trim_line_terminator(mut bytes: &[u8]) -> &[u8] {
    if bytes.ends_with(b"\n") {
        bytes = &bytes[..bytes.len() - 1];
    }
    if bytes.ends_with(b"\r") {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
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

/// Bytes a `next_after` cursor costs beyond its path: the JSON field name, the
/// `:line` suffix, and the separators.
const CURSOR_OVERHEAD: usize = 40;

/// Headroom for everything in the object that is not a match — the field
/// names, the braces, the counts — excluding the cursor, whose width depends on
/// the path it names and is charged at the point of truncation. Sized with
/// counts no search can exceed: a match needs at least a byte, so `file_limit`
/// bounds every count's decimal width.
fn envelope_reserve(file_limit: usize, may_leave_out: bool) -> Result<usize> {
    let widest = serde_json::to_string(&SearchResult {
        matches: Vec::new(),
        files_matched: file_limit,
        files_searched: file_limit,
        binary_files_skipped: file_limit,
        truncated: true,
        next_after: None,
        left_out: may_leave_out.then_some(LEFT_OUT_NOTE),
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
        // `matches` is the list itself; its length is the count.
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
                usize::try_from(result["files_matched"].as_u64().unwrap()).unwrap(),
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

    /// Paths where a separator meets a character below it in byte order.
    ///
    /// The walk is sorted with `Path::cmp` (component-wise) while a cursor is a
    /// string, so `a/hits` and `a.txt` order differently under the two: the walk
    /// yields `a/hits` first, but as strings `a.txt` is smaller. Resuming after
    /// `a/hits` then treats `a.txt` as already reported and drops it — with
    /// `truncated: false`, so nothing tells the caller a file went missing.
    #[tokio::test]
    async fn pagination_reports_every_file_when_a_directory_sorts_against_a_sibling() {
        let root = TempDir::new().unwrap();
        let dir = "a".repeat(60);
        std::fs::create_dir_all(root.path().join(&dir)).unwrap();
        // Long enough that one path fills a page, so the walk actually has to
        // resume across the boundary that matters rather than returning
        // everything in a single uncursored response.
        let names = [
            format!("{dir}/hits"),
            format!("{dir}.txt"),
            format!("{dir}0.txt"),
        ];
        for name in &names {
            std::fs::write(root.path().join(name), "needle\n").unwrap();
        }
        let policy = ExecutionPolicy::new(Duration::from_secs(5), 300, Vec::new())
            .unwrap()
            .with_max_file_bytes(1024 * 1024)
            .unwrap();
        let ctx = ExecutionContext::with_policy(root.path().to_path_buf(), policy);

        let mut after: Option<String> = None;
        let mut reported = std::collections::BTreeSet::new();
        let mut pages = 0;
        let mut terminated = false;
        // Bounded rather than `loop`, so a cursor that fails to advance is a
        // reported failure instead of a hung test.
        for _ in 0..10 {
            let mut args = serde_json::json!({"pattern": "needle", "files_only": true});
            if let Some(cursor) = &after {
                args["after"] = serde_json::Value::String(cursor.clone());
            }
            let output = search(&ctx, args).await.unwrap();
            let result = parsed(&output);
            pages += 1;
            for path in result["matches"].as_array().unwrap() {
                reported.insert(path.as_str().unwrap().to_owned());
            }
            if !result["truncated"].as_bool().unwrap() {
                terminated = true;
                break;
            }
            after = Some(result["next_after"].as_str().unwrap().to_owned());
        }

        assert!(
            pages > 1,
            "the budget must force a resume, or the cursor is never exercised"
        );
        assert_eq!(
            reported,
            names.into_iter().collect::<std::collections::BTreeSet<_>>(),
            "pagination silently omitted a file"
        );
        assert!(terminated, "pagination did not terminate");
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

    #[tokio::test]
    async fn ripgrep_matcher_handles_literals_words_unicode_and_line_endings() {
        let root = TempDir::new().unwrap();
        std::fs::write(
            root.path().join("text.txt"),
            "literal .* token\r\nconcatenate cat cat!\nCAFÉ café\nlast needle",
        )
        .unwrap();
        let policy = ExecutionPolicy::new(Duration::from_secs(5), 4096, Vec::new())
            .unwrap()
            .with_max_file_bytes(1024 * 1024)
            .unwrap();
        let ctx = ExecutionContext::with_policy(root.path().to_path_buf(), policy);

        let literal = search(
            &ctx,
            serde_json::json!({"pattern": ".*", "fixed_strings": true}),
        )
        .await
        .unwrap();
        assert_eq!(hits(&literal), "text.txt:1:literal .* token");

        let word = search(
            &ctx,
            serde_json::json!({"pattern": "cat", "word_regexp": true}),
        )
        .await
        .unwrap();
        assert_eq!(hits(&word), "text.txt:2:concatenate cat cat!");

        let unicode = search(
            &ctx,
            serde_json::json!({"pattern": "café", "case_insensitive": true}),
        )
        .await
        .unwrap();
        assert_eq!(hits(&unicode), "text.txt:3:CAFÉ café");

        let unterminated = search(&ctx, serde_json::json!({"pattern": "needle"}))
            .await
            .unwrap();
        assert_eq!(hits(&unterminated), "text.txt:4:last needle");
    }

    #[tokio::test]
    async fn honours_ignore_hidden_glob_scope_and_file_size_boundaries() {
        let root = TempDir::new().unwrap();
        std::fs::create_dir_all(root.path().join("src/nested")).unwrap();
        std::fs::create_dir(root.path().join(".git")).unwrap();
        std::fs::write(root.path().join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(root.path().join("ignored.txt"), "needle\n").unwrap();
        std::fs::write(root.path().join(".hidden.txt"), "needle\n").unwrap();
        std::fs::write(root.path().join("src/kept.rs"), "needle\n").unwrap();
        std::fs::write(root.path().join("src/nested/skip.md"), "needle\n").unwrap();
        std::fs::write(root.path().join("src/large.rs"), "needle plus padding").unwrap();
        let policy = ExecutionPolicy::new(Duration::from_secs(5), 4096, Vec::new())
            .unwrap()
            .with_max_file_bytes(16)
            .unwrap();
        let ctx = ExecutionContext::with_policy(root.path().to_path_buf(), policy);

        let workspace = search(&ctx, serde_json::json!({"pattern": "needle"}))
            .await
            .unwrap();
        assert!(!workspace.contains("ignored.txt"), "{workspace}");
        assert!(!workspace.contains(".hidden.txt"), "{workspace}");

        let output = search(
            &ctx,
            serde_json::json!({"pattern": "needle", "path": "src", "glob": "**/*.rs"}),
        )
        .await
        .unwrap();
        assert_eq!(hits(&output), "kept.rs:1:needle");
        assert!(!output.contains("skip.md"), "{output}");
        assert!(!output.contains("large.rs"), "{output}");
    }

    #[tokio::test]
    async fn binary_and_non_utf8_inputs_follow_ripgrep_semantics() {
        let root = TempDir::new().unwrap();
        std::fs::write(root.path().join("binary.dat"), b"needle\0hidden\n").unwrap();
        std::fs::write(root.path().join("lossy.txt"), b"needle \xff value\n").unwrap();
        let policy = ExecutionPolicy::new(Duration::from_secs(5), 4096, Vec::new())
            .unwrap()
            .with_max_file_bytes(1024)
            .unwrap();
        let ctx = ExecutionContext::with_policy(root.path().to_path_buf(), policy);

        let output = search(&ctx, serde_json::json!({"pattern": "needle"}))
            .await
            .unwrap();
        assert!(!hits(&output).contains("binary.dat"), "{output}");
        assert!(
            hits(&output).contains("lossy.txt:1:needle � value"),
            "{output}"
        );
    }

    #[tokio::test]
    async fn rejects_invalid_arguments_and_a_match_larger_than_the_budget() {
        let (root, ctx) = workspace(256);
        std::fs::write(
            root.path().join("huge.txt"),
            format!("needle {}\n", "x".repeat(512)),
        )
        .unwrap();

        for (args, expected) in [
            (
                serde_json::json!({"pattern": ""}),
                "pattern must not be empty",
            ),
            (
                serde_json::json!({"pattern": "needle", "glob": "["}),
                "invalid glob",
            ),
            (
                serde_json::json!({"pattern": "needle", "after": "not-a-cursor"}),
                "path:line",
            ),
        ] {
            let error = search(&ctx, args).await.unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }

        let error = search(
            &ctx,
            serde_json::json!({"pattern": "needle", "glob": "huge.txt"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("no single match fits"), "{error}");
    }

    #[test]
    fn dense_match_sink_stops_at_the_output_budget() {
        let reserve = envelope_reserve(1024 * 1024, false).unwrap();
        let mut accumulator = SearchAccumulator::new(512, reserve, None);
        let mut accepted = 0;
        for line in 1..=1_000_000 {
            if !accumulator.push("dense.txt", line, b"needle in every line\n", false) {
                break;
            }
            accepted += 1;
        }
        assert!(accumulator.truncated);
        assert_eq!(accepted, accumulator.rendered.len());
        assert!(accepted < 20, "accepted {accepted} matches before stopping");
    }

    #[tokio::test]
    async fn a_late_binary_marker_rolls_back_partial_hits_and_reports_the_skip() {
        let root = TempDir::new().unwrap();
        // grep-searcher's line buffer is 64 KiB. Put matches in its first
        // buffer and the NUL in a later one so this exercises rollback after
        // `matched`, not detection before the first match callback.
        let mut binary = "needle binary payload\n".repeat(4_000).into_bytes();
        binary.extend_from_slice(b"\0tail\n");
        std::fs::write(root.path().join("binary.dat"), binary).unwrap();
        std::fs::write(root.path().join("readable.txt"), "needle kept\n").unwrap();
        let policy = ExecutionPolicy::new(Duration::from_secs(5), 256 * 1024, Vec::new())
            .unwrap()
            .with_max_file_bytes(512 * 1024)
            .unwrap();
        let ctx = ExecutionContext::with_policy(root.path().to_path_buf(), policy);

        let output = search(&ctx, serde_json::json!({"pattern": "needle"}))
            .await
            .unwrap();
        let result = parsed(&output);
        assert_eq!(hits(&output), "readable.txt:1:needle kept");
        assert_eq!(result["binary_files_skipped"], 1);
        assert_eq!(result["files_matched"], 1);
    }

    #[tokio::test]
    async fn truncation_can_precede_a_late_binary_marker() {
        let root = TempDir::new().unwrap();
        let mut binary = "needle binary payload\n".repeat(4_000).into_bytes();
        binary.extend_from_slice(b"\0tail\n");
        std::fs::write(root.path().join("binary.dat"), binary).unwrap();
        let policy = ExecutionPolicy::new(Duration::from_secs(5), 512, Vec::new())
            .unwrap()
            .with_max_file_bytes(512 * 1024)
            .unwrap();
        let ctx = ExecutionContext::with_policy(root.path().to_path_buf(), policy);

        let output = search(&ctx, serde_json::json!({"pattern": "needle"}))
            .await
            .unwrap();
        let result = parsed(&output);
        assert_eq!(result["truncated"], true);
        assert_eq!(result["binary_files_skipped"], 0);
        assert!(hits(&output).starts_with("binary.dat:1:needle binary payload"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_file_does_not_discard_readable_results() {
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let root = TempDir::new().unwrap();
        let unreadable = root.path().join("unreadable.txt");
        std::fs::write(&unreadable, "needle hidden\n").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::write(root.path().join("readable.txt"), "needle kept\n").unwrap();
        let policy = ExecutionPolicy::new(Duration::from_secs(5), 4096, Vec::new())
            .unwrap()
            .with_max_file_bytes(1024)
            .unwrap();
        let ctx = ExecutionContext::with_policy(root.path().to_path_buf(), policy);

        let output = search(&ctx, serde_json::json!({"pattern": "needle"}))
            .await
            .unwrap();
        assert_eq!(hits(&output), "readable.txt:1:needle kept");

        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    proptest::proptest! {
        #[test]
        fn json_string_measurement_matches_serde(value in proptest::collection::vec(proptest::char::any(), 0..512)) {
            let value = value.into_iter().collect::<String>();
            proptest::prop_assert_eq!(json_string_len(&value), serde_json::to_string(&value).unwrap().len());
        }
    }
}
