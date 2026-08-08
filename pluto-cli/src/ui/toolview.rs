//! Presentation of a tool call: how its invocation and its result read in the
//! transcript.
//!
//! Most tools are opaque — `name(args)` over a muted body of raw output. The
//! filesystem tools are not: `write_file` and `edit_file` return a JSON report
//! carrying a unified diff (`pluto_engine::tools::diff`), and rendering that
//! JSON verbatim would bury the one thing the user wants to see. This module
//! turns such a report into a path-and-line-stat headline over a colored diff
//! body, and falls back to the opaque form for everything else.
//!
//! Pure and leaf-level: it reads a tool's name/args/output and the theme, never
//! `Screen`. That is what lets both `model` (which needs the truncation
//! predicate) and `components::transcript` (which renders) depend on it.

use serde::Deserialize;

use crate::theme::Theme;
use crate::ui::components::text::{styled, wrap_text};
use crate::ui::render::Span;

/// Body lines rendered for an ordinary tool result before truncation.
pub const MAX_TOOL_BODY_LINES: usize = 3;

/// Body lines rendered for a diff. Deliberately larger than
/// [`MAX_TOOL_BODY_LINES`]: for a file mutation the diff *is* the result, and
/// three lines of it is one hunk header plus two lines of context.
pub const MAX_DIFF_BODY_LINES: usize = 16;

/// Tools whose result is the `mutation_report` JSON from `pluto-engine`'s fs
/// tools. Anything else is treated as opaque output.
const DIFF_TOOLS: [&str; 2] = ["write_file", "edit_file"];

/// Whether this tool's headline is a mutation report.
///
/// Such a headline carries the path and the diff stat as one unit
/// (`edit_file(src/main.rs) +3 -1`), so it is the one kind that must not be
/// split into the verb/target columns the other tools align on.
pub(crate) fn is_mutation(name: &str) -> bool {
    DIFF_TOOLS.contains(&name)
}

/// Calls to the same tool in one batch collapse into a group at this count.
/// Two rows are still two rows: the collapse has to pay for the detail it hides.
pub(crate) const GROUP_MIN: usize = 3;

/// Targets named in a group's summary line before the `+n more` tail. Three
/// paths plus the tail is one wrapped row at a typical width, which is the
/// whole point of collapsing.
const GROUP_TARGETS_SHOWN: usize = 3;

/// How a tool's calls read once collapsed: `Reading 5 files…` while they run,
/// `Read 5 files` once they have. The noun is plural because a group is never
/// smaller than [`GROUP_MIN`].
///
/// `past` also names a *single* completed call (see [`call_verb`]), so a lone
/// read and a collapsed group speak with one voice — `Read` over `Read 5 files`
/// rather than `read_file(…)` over `Read 5 files`.
pub(crate) struct GroupVerb {
    present: &'static str,
    past: &'static str,
    noun: &'static str,
}

/// The verb for a tool whose calls collapse, or `None` for one whose calls
/// never do.
///
/// This is the single definition of what groups. The exemptions are expressed
/// by absence — `write_file`/`edit_file` (whose diff *is* the result) and
/// `bash` (whose command is the thing worth reading) are simply not listed —
/// so there is no second list that could drift out of step with [`DIFF_TOOLS`].
pub(crate) fn group_verb(name: &str) -> Option<GroupVerb> {
    match name {
        "read_file" => Some(GroupVerb {
            present: "Reading",
            past: "Read",
            noun: "files",
        }),
        "search_files" => Some(GroupVerb {
            present: "Searching",
            past: "Searched",
            noun: "patterns",
        }),
        "list_directory" => Some(GroupVerb {
            present: "Listing",
            past: "Listed",
            noun: "directories",
        }),
        _ => None,
    }
}

/// Whether calls to this tool collapse into a group when a batch holds
/// [`GROUP_MIN`] or more of them.
pub(crate) fn is_groupable(name: &str) -> bool {
    group_verb(name).is_some()
}

/// How one completed call to `name` reads: `Read`, `Searched`, `Listed`.
///
/// `None` for a tool with no verb, which keeps the raw `name(args)` headline.
/// The exemptions are the same ones grouping has, and for the same reason:
/// `bash`'s command and a mutation's diff *are* the result, and a verb in front
/// of them would push the thing worth reading further right.
pub(crate) fn call_verb(name: &str) -> Option<&'static str> {
    group_verb(name).map(|verb| verb.past)
}

/// The headline for a group of `count` calls to `name`: `Reading 5 files…`
/// while they are in flight, `Read 5 files` once they have all settled.
///
/// Falls back to the mechanical `name × count` for a tool with no verb, which
/// no caller should reach — grouping is gated on [`is_groupable`] — but which
/// keeps the function total rather than panicking inside a renderer.
pub(crate) fn group_headline(name: &str, count: usize, running: bool) -> String {
    let Some(verb) = group_verb(name) else {
        return format!("{name} × {count}");
    };
    if running {
        format!("{} {count} {}…", verb.present, verb.noun)
    } else {
        format!("{} {count} {}", verb.past, verb.noun)
    }
}

/// The target list beside a cemented group's headline: `main.rs, lib.rs,
/// +3 more`.
///
/// Built from [`call_target`] per member, so a group names its calls the way the
/// individual rows it replaced do — including `search_files`' `pattern in glob`
/// form, which needs no special case here. Only the lit half of each target is
/// shown: the group already sits under one verb, and four repetitions of the
/// same directory would spend the row on the part every member shares.
pub(crate) fn group_targets<'a>(name: &str, args: impl Iterator<Item = &'a str>) -> String {
    let targets: Vec<String> = args.map(|args| call_target(name, args).short()).collect();
    let shown = targets
        .iter()
        .take(GROUP_TARGETS_SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    match targets.len().saturating_sub(GROUP_TARGETS_SHOWN) {
        0 => shown,
        hidden => format!("{shown}, +{hidden} more"),
    }
}

/// The subset of `mutation_report` this view needs.
#[derive(Deserialize)]
struct MutationReport {
    path: String,
    diff: String,
    lines_added: usize,
    lines_removed: usize,
    #[serde(default)]
    diff_truncated: bool,
}

/// A tool result laid out for the transcript.
pub(crate) struct ToolView {
    /// Summary text, without the status marker the caller prefixes.
    pub headline: String,
    /// Body source lines, before wrapping.
    pub lines: Vec<String>,
    /// How many of `lines` render before the expand hint.
    pub budget: usize,
    /// Whether `lines` are diff lines, colored by their leading sign.
    diff: bool,
}

impl ToolView {
    pub fn is_truncated(&self) -> bool {
        self.lines.len() > self.budget
    }

    /// Styled spans for the first `count` body lines, each wrapped to `width`
    /// and indented two columns. Diff lines are colored by their leading sign;
    /// opaque output stays muted.
    pub fn spans(&self, count: usize, width: u16, theme: &Theme) -> Vec<Span> {
        let mut spans = Vec::new();
        for line in self.lines.iter().take(count) {
            let color = if self.diff {
                diff_color(line, theme)
            } else {
                theme.muted
            };
            for wrapped in wrap_text(line, width) {
                spans.push(styled(&format!("  {wrapped}"), color));
            }
        }
        spans
    }
}

/// Lay out `output` as the result of tool `name` invoked with `args`.
pub(crate) fn tool_view(name: &str, args: &str, output: &str) -> ToolView {
    match mutation_report(name, output) {
        Some(report) => {
            let truncated = if report.diff_truncated {
                " (diff truncated)"
            } else {
                ""
            };
            ToolView {
                headline: format!(
                    "{name}({}) +{} -{}{truncated}",
                    report.path, report.lines_added, report.lines_removed
                ),
                lines: report.diff.lines().map(str::to_owned).collect(),
                budget: MAX_DIFF_BODY_LINES,
                diff: true,
            }
        }
        None => ToolView {
            headline: call_label(name, args),
            lines: output.lines().map(str::to_owned).collect(),
            budget: MAX_TOOL_BODY_LINES,
            diff: false,
        },
    }
}

/// Whether this result renders more body lines than its budget.
///
/// Kept cheap — no body allocation — because it runs for every cemented item on
/// every frame (expand-ordinal numbering in `TranscriptView`, `/expand`
/// selection in `Screen`). `agrees_with_tool_view` pins it to `ToolView`.
pub(crate) fn is_truncated(name: &str, output: &str) -> bool {
    match mutation_report(name, output) {
        Some(report) => report.diff.lines().count() > MAX_DIFF_BODY_LINES,
        None => output.lines().count() > MAX_TOOL_BODY_LINES,
    }
}

/// How a tool invocation reads while it is still running. Tools that pass a
/// structured payload — an `edit_file` `args` carries the replacement text —
/// show the one field that identifies the call; every other tool shows its
/// arguments verbatim.
pub(crate) fn call_label(name: &str, args: &str) -> String {
    format!("{name}({})", call_target(name, args).text())
}

/// What identifies a call, split into the parts the transcript inks
/// differently.
///
/// One green row per call made every completed call look equally important and
/// buried the one word that distinguishes them. The split is what lets the
/// renderer mute the shared context and light the part that differs — the file,
/// the pattern, the command — without the renderer having to know how any tool
/// names its arguments.
pub(crate) struct CallTarget {
    /// Leading directories, trailing `/` included, or empty when the target is
    /// not a path.
    pub(crate) directory: String,
    /// The part that identifies the call at a glance: a basename, a search
    /// pattern, a command.
    pub(crate) name: String,
    /// A qualifier that belongs with `name` but is not it — currently only a
    /// scoped search's ` in {glob}`.
    pub(crate) scope: String,
}

impl CallTarget {
    /// The whole target as one string, for the places that render it in a
    /// single ink: `name(target)` labels and the live spinner rows.
    pub(crate) fn text(&self) -> String {
        format!("{}{}{}", self.directory, self.name, self.scope)
    }

    /// The target without its directory, for a group's target list.
    pub(crate) fn short(&self) -> String {
        format!("{}{}", self.name, self.scope)
    }
}

/// The one field of `args` that identifies a call — the path it touches, the
/// pattern it looks for, the command it runs. Shared by the individual call
/// label and by a group's target list, so both name a call the same way.
pub(crate) fn call_target(name: &str, args: &str) -> CallTarget {
    #[derive(Deserialize)]
    struct Identifying {
        #[serde(alias = "pattern", alias = "command")]
        absolute_path: Option<String>,
        glob: Option<String>,
    }
    const STRUCTURED: [&str; 6] = [
        "read_file",
        "write_file",
        "edit_file",
        "search_files",
        "list_directory",
        "bash",
    ];
    // Tools whose identifying field is a filesystem path, and so the only ones
    // whose target splits at the last `/`. A search pattern or a shell command
    // may well contain a slash without anything before it being a directory.
    const PATH_TOOLS: [&str; 4] = ["read_file", "write_file", "edit_file", "list_directory"];

    let whole = |text: &str| CallTarget {
        directory: String::new(),
        name: text.to_owned(),
        scope: String::new(),
    };
    if !STRUCTURED.contains(&name) {
        return whole(args);
    }
    // Unparsable args degrade to the raw payload rather than vanishing.
    let Ok(parsed) = serde_json::from_str::<Identifying>(args) else {
        return whole(args);
    };
    // `list_directory` is the one tool whose path is optional, and omitting it
    // means the workspace root — which is what `.` names. Every other tool
    // requires the field, so its absence there is malformed args, and the raw
    // payload says more than a bare `.` would.
    let Some(value) = parsed
        .absolute_path
        .or_else(|| (name == "list_directory").then(|| ".".to_owned()))
    else {
        return whole(args);
    };
    let (directory, value) = if PATH_TOOLS.contains(&name) {
        split_path(value)
    } else {
        (String::new(), value)
    };
    CallTarget {
        directory,
        name: value,
        scope: parsed
            .glob
            .map_or_else(String::new, |glob| format!(" in {glob}")),
    }
}

/// Split a path into its directories (trailing `/` kept, so the two halves
/// concatenate back to the original) and its basename. A path that ends in `/`
/// names no file, so it stays whole rather than lighting an empty basename.
fn split_path(path: String) -> (String, String) {
    match path.rfind('/') {
        Some(at) if at + 1 < path.len() => (path[..=at].to_owned(), path[at + 1..].to_owned()),
        _ => (String::new(), path),
    }
}

fn mutation_report(name: &str, output: &str) -> Option<MutationReport> {
    if !DIFF_TOOLS.contains(&name) {
        return None;
    }
    // A failed call returns its error string, not the report — parsing is the
    // discriminator, so no separate status check is needed here.
    serde_json::from_str(output).ok()
}

fn diff_color(line: &str, theme: &Theme) -> crossterm::style::Color {
    match line.as_bytes().first() {
        Some(b'+') => theme.tool_result,
        Some(b'-') => theme.error,
        Some(b'@') => theme.tool_call,
        _ => theme.muted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(diff: &str, truncated: bool) -> String {
        serde_json::json!({
            "operation": "edit",
            "path": "src/main.rs",
            "final_size": 10,
            "sha256": "0".repeat(64),
            "lines_added": 2,
            "lines_removed": 1,
            "diff": diff,
            "diff_truncated": truncated,
        })
        .to_string()
    }

    #[test]
    fn mutation_results_render_as_a_path_headline_over_diff_lines() {
        let view = tool_view(
            "edit_file",
            "{}",
            &report("@@ -1,2 +1,3 @@\n a\n-b\n+B\n+c", false),
        );
        assert_eq!(view.headline, "edit_file(src/main.rs) +2 -1");
        assert_eq!(view.lines.len(), 5);
        assert!(!view.is_truncated());

        let theme = Theme::dark();
        let colors: Vec<_> = view
            .spans(view.lines.len(), 40, &theme)
            .iter()
            .map(|span| match span {
                Span::Styled { style, .. } => style.foreground.unwrap(),
                other => panic!("expected styled span, got {other:?}"),
            })
            .collect();
        assert_eq!(
            colors,
            vec![
                theme.tool_call,   // @@ hunk header
                theme.muted,       // context
                theme.error,       // deletion
                theme.tool_result, // insertion
                theme.tool_result,
            ]
        );
    }

    #[test]
    fn a_truncated_engine_diff_is_flagged_in_the_headline() {
        let view = tool_view("edit_file", "{}", &report("@@ -1,1 +1,1 @@\n+x", true));
        assert!(
            view.headline.ends_with("+2 -1 (diff truncated)"),
            "{}",
            view.headline
        );
    }

    #[test]
    fn diffs_get_a_larger_body_budget_than_opaque_output() {
        let diff: String = (0..MAX_TOOL_BODY_LINES + 2)
            .map(|i| format!("+line{i}\n"))
            .collect();
        let output = report(diff.trim_end(), false);
        assert!(!is_truncated("edit_file", &output));
        // The same line count as plain output would already be truncated.
        assert!(is_truncated("bash", diff.trim_end()));
    }

    #[test]
    fn non_report_output_falls_back_to_the_opaque_form() {
        // An `edit_file` that failed returns its error string, not a report.
        let view = tool_view(
            "edit_file",
            r#"{"absolute_path":"/w/a.rs"}"#,
            "old_text was not found",
        );
        assert_eq!(view.headline, "edit_file(/w/a.rs)");
        assert_eq!(view.lines, vec!["old_text was not found"]);
        assert_eq!(view.budget, MAX_TOOL_BODY_LINES);
    }

    #[test]
    fn call_labels_show_paths_for_fs_tools_and_raw_args_otherwise() {
        assert_eq!(
            call_label("read_file", r#"{"absolute_path":"/w/a.rs","start_line":2}"#),
            "read_file(/w/a.rs)"
        );
        // Bash args are JSON on the wire; the command alone is what identifies
        // the call, not `{"command":"…"}`.
        assert_eq!(
            call_label("bash", r#"{"command":"cargo test --workspace"}"#),
            "bash(cargo test --workspace)"
        );
        // A bare string (older transcripts, hand-built calls) still shows.
        assert_eq!(call_label("bash", "cargo test"), "bash(cargo test)");
        // A search shows what it looked for, and where when it was scoped.
        assert_eq!(
            call_label("search_files", r#"{"pattern":"fn main"}"#),
            "search_files(fn main)"
        );
        assert_eq!(
            call_label("search_files", r#"{"pattern":"todo","glob":"**/*.rs"}"#),
            "search_files(todo in **/*.rs)"
        );
        // A listing names its directory, and the workspace root when the
        // optional path is omitted — `list_directory({"max_depth":2})` would
        // be a label made of plumbing.
        assert_eq!(
            call_label("list_directory", r#"{"absolute_path":"src/ui"}"#),
            "list_directory(src/ui)"
        );
        assert_eq!(
            call_label("list_directory", r#"{"max_depth":2}"#),
            "list_directory(.)"
        );
        // Unparsable fs args degrade to the raw payload rather than vanishing.
        assert_eq!(call_label("edit_file", "{partial"), "edit_file({partial)");
        // A missing path is only a root for `list_directory`; elsewhere it is
        // malformed, and the payload says more than a bare `.` would.
        assert_eq!(call_label("read_file", "{}"), "read_file({})");
    }

    /// The renderer inks a target's halves differently, so the split has to
    /// happen here, where what counts as a path is known. A search pattern or a
    /// shell command may contain a slash without anything before it being a
    /// directory.
    #[test]
    fn a_path_target_splits_into_a_directory_and_a_basename() {
        let split = |name: &str, args: &str| {
            let target = call_target(name, args);
            (target.directory, target.name, target.scope)
        };
        assert_eq!(
            split(
                "read_file",
                r#"{"absolute_path":"pluto-cli/src/ui/view.rs"}"#
            ),
            (
                "pluto-cli/src/ui/".to_string(),
                "view.rs".to_string(),
                String::new()
            )
        );
        // A bare name has no directory to mute.
        assert_eq!(
            split("read_file", r#"{"absolute_path":"Cargo.toml"}"#),
            (String::new(), "Cargo.toml".to_string(), String::new())
        );
        // A trailing slash names no file, so the path stays whole rather than
        // lighting an empty basename.
        assert_eq!(
            split("list_directory", r#"{"absolute_path":"src/ui/"}"#),
            (String::new(), "src/ui/".to_string(), String::new())
        );
        // A pattern is not a path: it is lit whole, and only its glob recedes.
        assert_eq!(
            split("search_files", r#"{"pattern":"a/b","glob":"**/*.rs"}"#),
            (String::new(), "a/b".to_string(), " in **/*.rs".to_string())
        );
        // Nor is a command.
        assert_eq!(
            split("bash", r#"{"command":"ls src/ui"}"#),
            (String::new(), "ls src/ui".to_string(), String::new())
        );
    }

    /// A lone call and a collapsed group speak with one voice — and a tool with
    /// no verb has none invented for it, because its raw name is what carries
    /// the result.
    #[test]
    fn a_single_call_borrows_the_group_verb_and_unverbed_tools_keep_their_name() {
        assert_eq!(call_verb("read_file"), Some("Read"));
        assert_eq!(call_verb("search_files"), Some("Searched"));
        assert_eq!(call_verb("list_directory"), Some("Listed"));
        for name in ["bash", "write_file", "edit_file", "unknown_tool"] {
            assert_eq!(call_verb(name), None, "{name}");
        }
    }

    /// A group's targets drop the directory every member shares: the row is
    /// already under one verb, and four copies of `pluto-cli/src/ui/` would
    /// spend it on the part that does not distinguish them.
    #[test]
    fn a_groups_targets_name_files_not_paths() {
        let args = [
            r#"{"absolute_path":"pluto-cli/src/ui/view.rs"}"#,
            r#"{"absolute_path":"pluto-cli/src/ui/mod.rs"}"#,
            r#"{"absolute_path":"pluto-cli/src/ui/state.rs"}"#,
            r#"{"absolute_path":"pluto-cli/src/theme.rs"}"#,
        ];
        assert_eq!(
            group_targets("read_file", args.iter().copied()),
            "view.rs, mod.rs, state.rs, +1 more"
        );
    }

    /// The cheap predicate and the laid-out view must never disagree, or the
    /// `#n` expand ordinals would number tools the renderer did not truncate.
    #[test]
    fn agrees_with_tool_view() {
        let long_diff: String = (0..MAX_DIFF_BODY_LINES + 1)
            .map(|i| format!("+l{i}\n"))
            .collect();
        let cases = [
            ("bash", "one\ntwo".to_string()),
            ("bash", (0..9).map(|i| format!("l{i}\n")).collect()),
            ("edit_file", report("@@ -1 +1 @@\n+x", false)),
            ("edit_file", report(long_diff.trim_end(), false)),
            ("edit_file", "not a report".to_string()),
        ];
        for (name, output) in cases {
            assert_eq!(
                is_truncated(name, &output),
                tool_view(name, "{}", &output).is_truncated(),
                "{name} / {output}"
            );
        }
    }
}
