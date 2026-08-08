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

/// The summary line under a cemented group: `src/main.rs, src/lib.rs, +3 more`.
///
/// Built from [`call_target`] per member, so a group's targets read exactly as
/// the parenthesized halves of the individual `read_file(path)` rows it
/// replaced — including `search_files`' `pattern in glob` form, which needs no
/// special case here.
pub(crate) fn group_targets<'a>(name: &str, args: impl Iterator<Item = &'a str>) -> String {
    let targets: Vec<String> = args.map(|args| call_target(name, args)).collect();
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
            headline: format!("{name}({})", call_target(name, args)),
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
    format!("{name}({})", call_target(name, args))
}

/// The one field of `args` that identifies a call — the path it touches, the
/// pattern it looks for, the command it runs. Shared by the individual call
/// label and by a group's target list, so both name a call the same way.
pub(crate) fn call_target(name: &str, args: &str) -> String {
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
    if !STRUCTURED.contains(&name) {
        return args.to_owned();
    }
    // Unparsable args degrade to the raw payload rather than vanishing.
    let Ok(parsed) = serde_json::from_str::<Identifying>(args) else {
        return args.to_owned();
    };
    // `list_directory` is the one tool whose path is optional, and omitting it
    // means the workspace root — which is what `.` names. Every other tool
    // requires the field, so its absence there is malformed args, and the raw
    // payload says more than a bare `.` would.
    let Some(path) = parsed
        .absolute_path
        .or_else(|| (name == "list_directory").then(|| ".".to_owned()))
    else {
        return args.to_owned();
    };
    match parsed.glob {
        Some(glob) => format!("{path} in {glob}"),
        None => path,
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
