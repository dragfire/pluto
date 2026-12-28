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

pub(crate) mod subagent;

use pluto_engine::tools::{PlanItem, PlanReport, PlanStatus};
use serde::Deserialize;
use std::path::Path;

use pluto_tui::geometry::{char_width, str_width};
use pluto_tui::markdown::Row;
use pluto_tui::render::{Attributes, Span, Style};
use pluto_tui::text::{styled, wrap_text};
use pluto_tui::theme::Theme;

/// Body lines rendered for an ordinary tool result before truncation.
pub const MAX_TOOL_BODY_LINES: usize = 3;
pub const MAX_TASK_BODY_LINES: usize = 16;

/// Display columns a cemented call's target keeps before it is elided.
///
/// A `bash` call is named by its command (see [`call_verb`]), and a command is
/// the one target with no natural length bound — a piped `grep` with four flags
/// wrapped over five rows and buried the result it introduced. 120 columns is
/// two rows at any width from ~66 up, which is the shape a tool row is supposed
/// to have: a headline you scan, not a paragraph you read.
///
/// The cut is on the *source* string, not on wrapped rows, deliberately: the
/// `#n` ordinal and `/expand <n>` numbering come from a width-free model
/// (`LiveContent::is_expandable_tool`), so a row-count cut would make the set of
/// expandable blocks change under a resize. Below ~66 columns a long command
/// still takes three rows; the alternative was ordinals that renumber when the
/// terminal moves.
///
/// Only the expanded form is unelided. `render_expanded_tool` builds its text
/// from an unelided [`call_target`]; both the live tool rail and the cemented
/// headline use `elided_target`, so a long command never pushes its rail open.
pub(crate) const MAX_TARGET_COLUMNS: u16 = 120;

/// The tools this CLI knows how to describe, as one closed set.
///
/// The wire name is classified here exactly once and matched as an enum
/// thereafter. Comparing it as a string at every use site — a `const` array
/// here, a `match name` there — would be as many chances to teach one of them
/// about a tool and forget the rest.
/// Adding a variant fails to compile at every site that must handle it.
///
/// `EnumString` derives the parse from the variant names, so `ReadFile` is
/// `read_file`: the wire spelling cannot drift from the variant it names.
/// This is a *second* source of truth for the wire names, and deliberately so:
/// the engine has no tool-name type to reuse — each tool returns its own
/// `&'static str` from `Named::name()`, and the registry only lists them at
/// runtime. What lives here is presentation vocabulary (which verb describes a
/// call, which argument identifies it) that the engine has no business owning.
///
/// The one thing that must not drift is the set of names itself, and a rename
/// in the engine would be silent — every read row would quietly degrade to
/// `Used read_file_v2(...)`. `every_known_tool_exists_in_the_engine_registry`
/// pins the two together instead.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, strum::EnumString, strum::IntoStaticStr, strum::EnumIter,
)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum KnownTool {
    ReadFile,
    SearchFiles,
    ListDirectory,
    EditFile,
    WriteFile,
    Bash,
    BashOutput,
    BashKill,
    UpdatePlan,
    /// Delegation and the four tools that inspect, steer or stop the children
    /// it produced. Registered by `tools::subagent::register_tools` rather than
    /// `build_registry`, so the registry cross-check below pins them against
    /// `SUBAGENT_TOOL_NAMES` instead.
    Delegate,
    SubagentStatus,
    SubagentSend,
    SubagentResult,
    SubagentCancel,
    /// The synthetic `/diff` block. Not an engine tool: `cement_session_diff`
    /// emits a `LiveContent::ToolComplete` under this name so the mutation
    /// renderer below draws its report the way it draws `write_file`/`edit_file`
    /// results. It is excluded from the engine-registry cross-check for that
    /// reason — the name cannot drift because no engine owns it.
    Diff,
}

impl KnownTool {
    /// Classify a wire name, or `None` for a tool this CLI has no vocabulary
    /// for — an MCP tool, a provider builtin, anything added since.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        name.parse().ok()
    }

    /// Whether this tool's result is the `mutation_report` JSON from
    /// `pluto-engine`'s `fs` tools, or the synthetic `/diff` variant. Anything
    /// else is treated as opaque output.
    fn is_mutation(self) -> bool {
        matches!(self, Self::WriteFile | Self::EditFile | Self::Diff)
    }

    /// Whether this tool's result is a `Listing` payload.
    fn is_listing(self) -> bool {
        matches!(self, Self::ListDirectory | Self::SearchFiles)
    }

    /// Whether this tool's result is the engine's plan report.
    fn is_plan(self) -> bool {
        matches!(self, Self::UpdatePlan)
    }

    /// Whether this tool acts on subagents, and so is described by
    /// [`subagent::headline`] from its payloads rather than by a target key.
    fn is_subagent(self) -> bool {
        matches!(
            self,
            Self::Delegate
                | Self::SubagentStatus
                | Self::SubagentSend
                | Self::SubagentResult
                | Self::SubagentCancel
        )
    }
}

/// Presentation class used by the compact activity rail.
///
/// The class is deliberately separate from the existing grouped-tool policy:
/// the rail preserves chronology and can coalesce a mixed run of exploratory
/// calls, while the normal transcript still groups only one tool at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallClass {
    Explore {
        present: &'static str,
        past: &'static str,
        noun: &'static str,
    },
    Mutate {
        present: &'static str,
        past: &'static str,
    },
    Shell {
        present: &'static str,
        past: &'static str,
        completed: &'static str,
    },
    /// A plan update: no file, no command, no rows read.
    ///
    /// Its own class rather than `Explore` because `Explore` is what makes a
    /// tool groupable, and three plan updates collapsed into "Updated 3 plans"
    /// would hide the only thing worth seeing — the latest list. Its own class
    /// rather than `Opaque` because `Opaque` has no verb, and the row would
    /// read `update_plan({"items":…})` where every neighbour names an action.
    TaskList {
        present: &'static str,
        past: &'static str,
    },
    /// A call that acts on subagents.
    ///
    /// Its own class rather than `Explore` for the same reason as `TaskList`:
    /// `Explore` is what makes a tool groupable, and "Delegated 3 subagents"
    /// would hide the ordinals that are the user's only handle on a child. Its
    /// own class rather than `Opaque` because `Opaque` has no verb and renders
    /// the raw argument payload as the target — which for `delegate` is the
    /// entire prompt, and for `subagent_send` the entire steering message.
    Subagent {
        present: &'static str,
        past: &'static str,
    },
    Opaque {
        present: &'static str,
        past: &'static str,
    },
}

/// Classify every tool before the rail decides whether it can fold it.
///
/// Matched exhaustively on [`KnownTool`], so a new variant is a compile error
/// here rather than a silent fall into `Opaque`. Only a genuinely unknown tool
/// reaches the catch-all.
pub(crate) fn call_class(name: &str) -> CallClass {
    let Some(tool) = KnownTool::parse(name) else {
        return CallClass::Opaque {
            present: "Using",
            past: "Used",
        };
    };
    match tool {
        KnownTool::ReadFile => CallClass::Explore {
            present: "Reading",
            past: "Read",
            noun: "files",
        },
        KnownTool::SearchFiles => CallClass::Explore {
            present: "Searching",
            past: "Searched",
            noun: "patterns",
        },
        KnownTool::ListDirectory => CallClass::Explore {
            present: "Listing",
            past: "Listed",
            noun: "directories",
        },
        KnownTool::EditFile => CallClass::Mutate {
            present: "Editing",
            past: "Edited",
        },
        KnownTool::WriteFile => CallClass::Mutate {
            present: "Writing",
            past: "Wrote",
        },
        KnownTool::Diff => CallClass::Mutate {
            present: "Changing",
            past: "Changed",
        },
        KnownTool::UpdatePlan => CallClass::TaskList {
            present: "Planning",
            past: "Updated plan",
        },
        KnownTool::Bash => CallClass::Shell {
            present: "Running",
            past: "Ran",
            completed: "Bash",
        },
        // Background-task control calls are not shell commands: `Shell` would
        // label them `Ran` and misread `bash_output`'s `task_id` target, and
        // `Opaque` never folds into an aggregate row (`can_join_activity_calls`).
        KnownTool::BashOutput => CallClass::Opaque {
            present: "Checking background task",
            past: "Checked background task",
        },
        KnownTool::BashKill => CallClass::Opaque {
            present: "Stopping background task",
            past: "Stopped background task",
        },
        KnownTool::Delegate => CallClass::Subagent {
            present: "Delegating",
            past: "Delegated",
        },
        KnownTool::SubagentStatus => CallClass::Subagent {
            present: "Checking",
            past: "Checked",
        },
        KnownTool::SubagentSend => CallClass::Subagent {
            present: "Sending to",
            past: "Sent to",
        },
        KnownTool::SubagentResult => CallClass::Subagent {
            present: "Collecting",
            past: "Collected",
        },
        KnownTool::SubagentCancel => CallClass::Subagent {
            present: "Cancelling",
            past: "Cancelled",
        },
    }
}

impl CallClass {
    pub(crate) fn present(self) -> &'static str {
        match self {
            Self::Explore { present, .. }
            | Self::Mutate { present, .. }
            | Self::Shell { present, .. }
            | Self::TaskList { present, .. }
            | Self::Subagent { present, .. }
            | Self::Opaque { present, .. } => present,
        }
    }

    pub(crate) fn past(self) -> &'static str {
        match self {
            Self::Explore { past, .. }
            | Self::Mutate { past, .. }
            | Self::Shell { past, .. }
            | Self::TaskList { past, .. }
            | Self::Subagent { past, .. }
            | Self::Opaque { past, .. } => past,
        }
    }
}

/// Whether a partial provider call can be a large, generated file payload.
///
/// This keeps the wire-name classification next to the rest of the closed tool
/// vocabulary, while the caller chooses its own typed UI state and wording.
pub(crate) fn is_file_mutation_tool(name: &str) -> bool {
    matches!(
        KnownTool::parse(name),
        Some(KnownTool::EditFile | KnownTool::WriteFile)
    )
}

/// How a call still being assembled by the provider is described.
///
/// Deliberately not `CallClass::present()`: "Editing" claims the edit is
/// happening, and at this point nothing has been dispatched, approved, or
/// written. Every label here is in the *preparing* tense for that reason.
///
/// The name may be a partial prefix — `edit_fi` parses to nothing — so an
/// unclassifiable name degrades to the neutral wording rather than echoing an
/// untrusted provider string into the frame.
pub(crate) fn preparation_label(name: &str) -> &'static str {
    let Some(tool) = KnownTool::parse(name) else {
        return "Preparing changes";
    };
    match tool {
        KnownTool::EditFile => "Preparing edit",
        KnownTool::WriteFile => "Preparing write",
        // Only file-mutation tools reach a preparation row today (see
        // `is_file_mutation_tool`); listed rather than caught by `_` so adding
        // a tool here is a decision instead of a silent fall-through.
        KnownTool::ReadFile
        | KnownTool::SearchFiles
        | KnownTool::ListDirectory
        | KnownTool::Bash
        | KnownTool::BashOutput
        | KnownTool::BashKill
        | KnownTool::Diff
        | KnownTool::UpdatePlan
        | KnownTool::Delegate
        | KnownTool::SubagentStatus
        | KnownTool::SubagentSend
        | KnownTool::SubagentResult
        | KnownTool::SubagentCancel => "Preparing changes",
    }
}

/// A bounded, argument-free description of work that is still in flight.
///
/// This is intentionally narrower than call_label and the compact rail. The
/// persistent state band is refreshed frequently and must not copy raw
/// arguments into volatile terminal frames: commands, search patterns, file
/// paths, replacement text, provider builtin names, and credentials can all
/// live there. The known-tool classification gives the band useful verbs
/// without accepting any of that payload. Unknown names degrade to the same
/// neutral description rather than echoing an untrusted provider string.
#[cfg(test)]
pub(crate) fn running_activity_summary(name: &str, count: usize) -> String {
    let plural = count != 1;
    let Some(tool) = KnownTool::parse(name) else {
        return if plural {
            format!("using {count} tools")
        } else {
            "using a tool".to_string()
        };
    };

    match tool {
        KnownTool::ReadFile => {
            if plural {
                format!("reading {count} files")
            } else {
                "reading a file".to_string()
            }
        }
        KnownTool::SearchFiles => {
            if plural {
                format!("running {count} searches")
            } else {
                "searching project files".to_string()
            }
        }
        KnownTool::ListDirectory => {
            if plural {
                format!("listing {count} directories")
            } else {
                "listing a directory".to_string()
            }
        }
        KnownTool::EditFile => {
            if plural {
                format!("editing {count} files")
            } else {
                "editing a file".to_string()
            }
        }
        KnownTool::WriteFile => {
            if plural {
                format!("writing {count} files")
            } else {
                "writing a file".to_string()
            }
        }
        KnownTool::Bash => {
            if plural {
                format!("running {count} commands")
            } else {
                "running a command".to_string()
            }
        }
        KnownTool::BashOutput => {
            if plural {
                format!("checking {count} background tasks")
            } else {
                "checking a background task".to_string()
            }
        }
        KnownTool::BashKill => {
            if plural {
                format!("stopping {count} background tasks")
            } else {
                "stopping a background task".to_string()
            }
        }
        KnownTool::UpdatePlan => {
            if plural {
                format!("updating the plan ({count} times)")
            } else {
                "updating the plan".to_string()
            }
        }
        KnownTool::Diff => {
            if plural {
                format!("checking {count} changes")
            } else {
                "checking changes".to_string()
            }
        }
        KnownTool::Delegate => {
            if plural {
                format!("delegating to {count} subagents")
            } else {
                "delegating to a subagent".to_string()
            }
        }
        KnownTool::SubagentStatus => {
            if plural {
                format!("checking subagents ({count} times)")
            } else {
                "checking subagents".to_string()
            }
        }
        KnownTool::SubagentSend => {
            if plural {
                format!("steering {count} subagents")
            } else {
                "steering a subagent".to_string()
            }
        }
        KnownTool::SubagentResult => {
            if plural {
                format!("collecting subagent results ({count} times)")
            } else {
                "collecting subagent results".to_string()
            }
        }
        KnownTool::SubagentCancel => {
            if plural {
                format!("cancelling subagents ({count} times)")
            } else {
                "cancelling subagents".to_string()
            }
        }
    }
}

/// Whether this tool's result is a mutation report — a file was changed, and
/// the diff of that change *is* the result.
///
/// Callers use this to decide what gets *promoted* out of the activity rail
/// into a block of its own. It no longer says anything about headline shape: a
/// mutation renders as `Edited src/main.rs +3 -1`, in the same verb/target
/// columns every other tool aligns on, with the counts inked like the diff rows
/// they count.
pub(crate) fn is_mutation(name: &str) -> bool {
    KnownTool::parse(name).is_some_and(KnownTool::is_mutation)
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
    match call_class(name) {
        CallClass::Explore {
            present,
            past,
            noun,
        } => Some(GroupVerb {
            present,
            past,
            noun,
        }),
        CallClass::Mutate { .. }
        | CallClass::Shell { .. }
        | CallClass::TaskList { .. }
        | CallClass::Subagent { .. }
        | CallClass::Opaque { .. } => None,
    }
}

/// How one completed call to `name` reads: `Read`, `Searched`, `Listed`,
/// `Bash`, `Edited`, `Wrote`.
///
/// Naming an action is a separate question from grouping, and this returns a
/// verb for every tool the CLI has vocabulary for — `bash` and the two
/// mutations included, none of which collapse into a group. Conflating the two
/// left `edit_file(path)` as the one row that named a *tool* where its
/// neighbours named what happened.
///
/// Only a tool with no vocabulary has no verb; those fall back to their own
/// name.
pub(crate) fn call_verb(name: &str) -> Option<&'static str> {
    // Keep CallClass::Opaque so rail grouping never folds these calls, while
    // transcript rows still read as human verbs rather than `bash_output(...)`.
    match KnownTool::parse(name) {
        Some(KnownTool::BashOutput) => return Some("Checked"),
        Some(KnownTool::BashKill) => return Some("Stopped"),
        _ => {}
    }
    match call_class(name) {
        CallClass::Explore { past, .. } => Some(past),
        CallClass::Shell { completed, .. } => Some(completed),
        CallClass::Mutate { past, .. } => Some(past),
        CallClass::TaskList { past, .. } => Some(past),
        CallClass::Subagent { past, .. } => Some(past),
        CallClass::Opaque { .. } => None,
    }
}

/// Verb for an in-flight row. `Searching` claims progress rather than the
/// finished result `Searched` asserts beside a still-turning spinner; `Bash`
/// and `Read` already read cleanly while running.
pub(crate) fn running_call_verb(name: &str) -> Option<&'static str> {
    match KnownTool::parse(name) {
        Some(KnownTool::BashOutput) => return Some("Checking"),
        Some(KnownTool::BashKill) => return Some("Stopping"),
        _ => {}
    }
    if KnownTool::parse(name) == Some(KnownTool::SearchFiles) {
        return Some(call_class(name).present());
    }
    call_verb(name)
}

/// The headline for a group of `count` calls to `name`: `Reading 5 files…`
/// while they are in flight, `Read 5 files` once they have all settled.
///
/// Falls back to the mechanical `name × count` for a tool with no verb, which
/// no caller should reach — grouping is gated on [`group_verb`] — but which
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
    // No child index: a group only ever folds `CallClass::Explore` calls, and
    // `can_join_activity_calls` refuses to join a subagent call precisely
    // because the ordinal it names is the reader's handle on that child.
    let children = subagent::ChildIndex::default();
    let targets: Vec<String> = args
        .map(|args| call_target(name, args, &children).short())
        .collect();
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
    /// `create`, `overwrite`, `append`, or `edit`. Only `create` is special:
    /// see [`MutationReport::is_create`].
    #[serde(default)]
    operation: String,
    path: String,
    diff: String,
    lines_added: usize,
    lines_removed: usize,
    #[serde(default)]
    diff_truncated: bool,
}

impl MutationReport {
    /// Whether this mutation brought the file into existence.
    ///
    /// A create diffs against nothing, so every row is an insertion and the
    /// "diff" is just the file. The line count in the headline already says
    /// everything those rows would: they are the file's content, not a record
    /// of what changed about it.
    fn is_create(&self) -> bool {
        self.operation == "create"
    }
}

/// The subset of a `list_directory` / `search_files` result this view needs.
///
/// One struct for both because the two shapes differ only in what their row
/// array is called; every field is optional so a result carrying neither is
/// simply not a listing — a failed call's error string therefore falls
/// through to the opaque form.
#[derive(Deserialize)]
struct ListingResult {
    entries: Option<Vec<String>>,
    matches: Option<Vec<String>>,
    files_matched: Option<usize>,
    #[serde(default)]
    truncated: bool,
}

impl ListingResult {
    /// The rows this result renders as its body.
    fn rows(self) -> Option<(Vec<String>, Option<usize>, bool)> {
        let files_matched = self.files_matched;
        let truncated = self.truncated;
        let rows = self.entries.or(self.matches)?;
        Some((rows, files_matched, truncated))
    }
}

/// How a listing reads beside its headline: `3 entries`, `12 matches in 4
/// files`. A `files_matched` count is what distinguishes a search from a
/// listing, so it also picks the noun.
fn listing_detail(rows: usize, files_matched: Option<usize>, truncated: bool) -> String {
    let mut detail = match files_matched {
        Some(files) => format!(
            "{} in {}",
            plural(rows, "match", "matches"),
            plural(files, "file", "files")
        ),
        None => plural(rows, "entry", "entries"),
    };
    if truncated {
        detail.push_str(" (truncated)");
    }
    detail
}

fn plural(count: usize, one: &str, many: &str) -> String {
    let noun = if count == 1 { one } else { many };
    format!("{count} {noun}")
}

/// Shared by the truncation predicate and renderer so they agree at the limit.
/// A line exactly `columns` wide fits without a hint or cut.
fn clips_line(line: &str, columns: usize) -> bool {
    str_width(line) as usize > columns
}

/// Keep at most `columns` display columns, flattening line breaks before the
/// cut. The ellipsis uses one extra column, which callers must reserve.
pub(crate) fn clip_columns(text: &str, columns: usize) -> String {
    let flattened = text.replace(['\n', '\r'], " ");
    if str_width(&flattened) as usize <= columns {
        return flattened;
    }
    let mut kept = String::new();
    let mut width = 0usize;
    for character in flattened.chars() {
        let next = width + pluto_tui::geometry::char_width(character) as usize;
        if next > columns {
            break;
        }
        kept.push(character);
        width = next;
    }
    kept.push('…');
    kept
}

/// Parse a listing result, or `None` when `name` is not a listing tool or the
/// output is not one — a failed call returns its error string, and parsing is
/// the discriminator, exactly as it is for [`mutation_report`].
fn listing_result(name: &str, output: &str) -> Option<ListingResult> {
    if !KnownTool::parse(name).is_some_and(KnownTool::is_listing) {
        return None;
    }
    serde_json::from_str(output).ok()
}

/// Render the engine-owned task-list report without duplicating its wire type.
fn plan_body(report: PlanReport) -> (Vec<PlanItem>, String) {
    let detail = format!("{} of {} done", report.done, report.total);
    (report.items, detail)
}

/// Parse a plan result, or `None` when `name` is not the plan tool or the
/// output is not one — the same discriminator [`listing_result`] uses.
fn plan_result(name: &str, output: &str) -> Option<PlanReport> {
    if !KnownTool::parse(name).is_some_and(KnownTool::is_plan) {
        return None;
    }
    serde_json::from_str(output).ok()
}

/// Widest line-number gutter a diff renders, in columns. A six-digit number
/// already names a line in a million-line file; past that the gutter would cost
/// the body more room than the number is worth.
const MAX_GUTTER_COLUMNS: usize = 6;

/// Columns of diff text the gutter refuses to squeeze below. At a narrow width
/// the number is the first thing to go: the line it labels is what the reader
/// came for.
const MIN_GUTTERED_TEXT_COLUMNS: u16 = 8;

/// How a diff body numbers its rows, chosen per render from the width available
/// and the numbers the diff actually holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Gutter {
    /// No room for numbers; the body renders as it did before there were any.
    None,
    /// One column: the old number on a deletion, the new one otherwise (see
    /// [`DiffRow::gutter`]).
    Single { columns: usize },
}

impl Gutter {
    /// Columns this gutter takes from the text, its trailing separator
    /// included. The two-column body indent is not part of it.
    fn columns(&self) -> u16 {
        match self {
            Gutter::None => 0,
            Gutter::Single { columns } => {
                pluto_tui::geometry::capped_u16(columns.saturating_add(1))
            }
        }
    }

    /// The gutter cell for `row`, or the blank one a wrapped continuation row
    /// carries — a repeated number would claim the same source line starts
    /// twice.
    fn cell(&self, row: Option<&DiffRow>) -> String {
        let pad = |number: Option<usize>, columns: usize| {
            let label = number.map(|number| number.to_string()).unwrap_or_default();
            let fill = columns.saturating_sub(str_width(&label) as usize);
            format!("{}{label} ", " ".repeat(fill))
        };
        match self {
            Gutter::None => String::new(),
            Gutter::Single { columns } => pad(row.and_then(DiffRow::gutter), *columns),
        }
    }
}

/// One row of a unified diff with the line numbers it occupies on each side.
///
/// Both sides are kept because the gutter picks between them per row: a
/// deletion shows where it *was*, everything else where it *is* (see
/// [`DiffRow::gutter`]). Neither side alone can number the whole diff.
struct DiffRow {
    /// Line number in the pre-edit file: `Some` for deletions and context,
    /// `None` for insertions, hunk headers, and rows no header accounted for.
    old: Option<usize>,
    /// Line number in the post-edit file: `Some` for insertions and context,
    /// `None` for deletions, hunk headers, and unaccounted rows.
    new: Option<usize>,
    /// The diff line verbatim, leading sign included.
    text: String,
}

impl DiffRow {
    /// The number this row's single gutter shows.
    ///
    /// A deletion is only in the old file, so it shows the old number;
    /// everything else that has a number is in the new file and shows that one.
    /// The sign already tells the reader which file the number belongs to,
    /// which is what lets one column serve both sides unambiguously.
    fn gutter(&self) -> Option<usize> {
        match self.text.as_bytes().first() {
            Some(b'-') => self.old,
            _ => self.new,
        }
    }
}

/// A tool result's body: opaque output lines, or a numbered unified diff.
enum Body {
    /// Raw output lines, before wrapping.
    Opaque(Vec<String>),
    /// Engine-owned task items, retaining status so cemented rows can use the
    /// same semantic ink and completion treatment as the live panel.
    TaskList(Vec<PlanItem>),
    /// Diff rows, colored by their leading sign and numbered in a gutter.
    Diff(Vec<DiffRow>),
}

impl Body {
    /// Source lines, before wrapping. Not the rendered row count: a long line
    /// wraps into several rows, and the budget counts source lines.
    fn len(&self) -> usize {
        match self {
            Body::Opaque(lines) => lines.len(),
            Body::TaskList(items) => items.len(),
            Body::Diff(rows) => rows.len(),
        }
    }
}

/// A mutation's line counts, kept as numbers rather than baked into the
/// headline string.
///
/// The two halves mean exactly what the `+`/`-` rows below them mean, so they
/// are colored the same way — which a `String` could not express. The text form
/// survives in [`ToolView::headline`] for the callers that print a headline
/// whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DiffStat {
    added: usize,
    /// `None` for a create: it removed nothing, and a ` -0` that can never read
    /// otherwise is a column spent saying so.
    removed: Option<usize>,
    /// Whether the engine cut the diff before the CLI ever saw it. Not
    /// recoverable by expanding — the rows are gone from the result — so the
    /// headline is the only place that can say so.
    diff_truncated: bool,
}

impl DiffStat {
    /// The stat as it renders beside a target: `+2` green, `-1` red, the
    /// truncation note muted. Leads with the separating space so a caller can
    /// append it unconditionally.
    fn spans(&self, theme: &Theme) -> Vec<Span> {
        let mut spans = vec![styled(&format!(" +{}", self.added), theme.tool_result)];
        if let Some(removed) = self.removed {
            spans.push(styled(&format!(" -{removed}"), theme.error));
        }
        if self.diff_truncated {
            spans.push(styled(" (diff truncated)", theme.muted));
        }
        spans
    }

    /// The same stat as text, for the headline string.
    fn text(&self) -> String {
        let removed = match self.removed {
            Some(removed) => format!(" -{removed}"),
            None => String::new(),
        };
        let truncated = if self.diff_truncated {
            " (diff truncated)"
        } else {
            ""
        };
        format!(" +{}{removed}{truncated}", self.added)
    }
}

/// A tool result laid out for the transcript.
pub(crate) struct ToolView {
    /// Summary text, without the status marker the caller prefixes.
    pub headline: String,
    /// The path or pattern this call names, already split into directory,
    /// basename and scope.
    ///
    /// Carried on the view rather than re-derived by the renderer from `args`,
    /// because a mutation's target comes from its *report* — the
    /// workspace-relative path the engine wrote — not from the absolute path in
    /// its arguments.
    target: CallTarget,
    /// A mutation's line counts, or `None` for a tool that changed no file.
    stat: Option<DiffStat>,
    /// What the result amounted to, lifted out of a structured summary:
    /// `3 entries`, `12 matches in 4 files`. Rendered beside the headline, in
    /// muted ink, by the callers that build a headline from a verb and target.
    pub detail: Option<String>,
    /// Body lines, before wrapping.
    body: Body,
    /// How many body lines render before the expand hint, or `None` for a body
    /// that always renders whole.
    ///
    /// A mutation is `None`: the diff *is* the result, and a budget here meant a
    /// `write_file` showed no diff at all and a routine edit showed half of one.
    /// What a mutation body holds is already bounded upstream, by the engine's
    /// `MAX_DIFF_LINES` — a model-context budget, not a display one.
    budget: Option<usize>,
    /// Whether the cemented headline drops part of its target (see
    /// [`MAX_TARGET_COLUMNS`]). A second, independent reason this block shows
    /// less than it holds — a two-line `bash` result whose command was cut is
    /// still expandable.
    target_elided: bool,
    /// Fixed column limit for collapsed report rows. Keep full text in `body`
    /// so expansion can recover it; keep this independent of terminal width so
    /// expandable ordinals remain stable across resize.
    line_columns: Option<usize>,
}

impl ToolView {
    /// This call's target, elided to [`MAX_TARGET_COLUMNS`] as a cemented
    /// headline renders it.
    pub fn elided_target(&self) -> CallTarget {
        self.target.elided()
    }

    /// The line-count spans that follow the target, empty for a call that
    /// changed no file.
    pub fn stat_spans(&self, theme: &Theme) -> Vec<Span> {
        match &self.stat {
            Some(stat) => stat.spans(theme),
            None => Vec::new(),
        }
    }

    /// How many of this body's lines render: the whole body, or as much of it
    /// as the budget allows.
    pub fn shown_lines(&self) -> usize {
        match self.budget {
            Some(budget) => budget.min(self.len()),
            None => self.len(),
        }
    }

    /// Body source lines, before wrapping.
    pub fn len(&self) -> usize {
        self.body.len()
    }

    /// Whether the collapsed form hides body lines, clips a report line, or
    /// elides the target. This predicate stays width-free so expand ordinals
    /// remain stable across resize.
    pub fn is_truncated(&self) -> bool {
        self.len() > self.shown_lines() || self.target_elided || self.body_line_clipped()
    }

    /// Whether a report line exceeds the fixed collapsed column limit.
    fn body_line_clipped(&self) -> bool {
        let Some(columns) = self.line_columns else {
            return false;
        };
        match &self.body {
            Body::Opaque(lines) => lines.iter().any(|line| clips_line(line, columns)),
            // Only free-text report bodies use this limit.
            Body::TaskList(_) | Body::Diff(_) => false,
        }
    }

    /// Body lines the render budget hides. Zero when the body fits and only the
    /// headline was cut, which is why the expand hint has two wordings.
    pub fn hidden_lines(&self) -> usize {
        self.len().saturating_sub(self.shown_lines())
    }

    /// The headline with its detail appended, for the callers that render a
    /// headline as one string rather than as verb-and-target spans.
    pub fn headline_with_detail(&self) -> String {
        match &self.detail {
            Some(detail) => format!("{} — {detail}", self.headline),
            None => self.headline.clone(),
        }
    }

    /// Rows for the first `count` body lines, each wrapped to `width` and
    /// indented two columns. Diff lines are colored by their leading sign and
    /// carry a right-aligned line-number gutter; opaque output stays muted.
    ///
    /// Returns rows rather than spans because a diff row is two inks: the
    /// gutter is muted scaffolding and must not read as part of the line it
    /// numbers, which a single span per row could not express.
    pub fn rows(&self, count: usize, width: u16, theme: &Theme) -> Vec<Row> {
        match &self.body {
            Body::Opaque(lines) => lines
                .iter()
                .take(count)
                .flat_map(|line| wrap_text(line, width))
                .map(|wrapped| vec![styled(&format!("  {wrapped}"), theme.muted)])
                .collect(),
            Body::TaskList(items) => task_list_body(items, count, width, theme),
            Body::Diff(rows) => diff_body(rows, count, width, theme),
        }
    }

    /// Rows for the collapsed form. Report rows are clipped here while
    /// [`Self::rows`] keeps the complete text for expansion.
    pub fn collapsed_rows(&self, width: u16, theme: &Theme) -> Vec<Row> {
        let Some(columns) = self.line_columns else {
            return self.rows(self.shown_lines(), width, theme);
        };
        // Reserve one column for the ellipsis; `width` excludes the indent.
        let budget = columns.min(usize::from(width.saturating_sub(1)));
        match &self.body {
            Body::Opaque(lines) => lines
                .iter()
                .take(self.shown_lines())
                // Lines within the fixed limit wrap intact; only clipped rows
                // need the expand hint.
                .flat_map(|line| {
                    if clips_line(line, columns) {
                        vec![clip_columns(line, budget)]
                    } else {
                        wrap_text(line, width)
                    }
                })
                .map(|shown| vec![styled(&format!("  {shown}"), theme.muted)])
                .collect(),
            Body::TaskList(_) | Body::Diff(_) => self.rows(self.shown_lines(), width, theme),
        }
    }
}

fn task_list_body(items: &[PlanItem], count: usize, width: u16, theme: &Theme) -> Vec<Row> {
    let content_width = width.saturating_sub(4).max(1);
    let mut rows = Vec::new();
    for item in items.iter().take(count) {
        let (marker, marker_color, text_color, strikethrough) = match item.status {
            PlanStatus::Pending => ("○", theme.muted, theme.foreground, false),
            PlanStatus::InProgress => ("◐", theme.reasoning, theme.foreground, false),
            PlanStatus::Done => ("●", theme.tool_result, theme.muted, true),
        };
        for (index, wrapped) in wrap_text(&item.content, content_width)
            .into_iter()
            .enumerate()
        {
            let prefix = if index == 0 {
                format!("  {marker} ")
            } else {
                "    ".to_string()
            };
            rows.push(vec![
                styled(&prefix, marker_color),
                Span::styled(
                    wrapped,
                    Style {
                        foreground: Some(text_color),
                        attributes: Attributes {
                            strikethrough,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                ),
            ]);
        }
    }
    rows
}

/// Diff rows over a gutter whose width is fixed for the whole diff, so every
/// row's text starts in the same column — including the rows a truncated body
/// hides, which keeps a collapsed body and its `/expand` form aligned
/// identically.
///
/// Each row is a muted gutter span followed by the line in its own diff ink.
fn diff_body(rows: &[DiffRow], count: usize, width: u16, theme: &Theme) -> Vec<Row> {
    let gutter = gutter_for(rows, width);
    let text_width = width.saturating_sub(gutter.columns());

    let mut body = Vec::new();
    for row in rows.iter().take(count) {
        let color = diff_color(&row.text, theme);
        // The first wrapped row carries the numbers; every continuation row
        // after it carries the same gutter, blank.
        let mut cell = Some(row);
        for wrapped in wrap_text(&row.text, text_width) {
            // Two columns of indent, then the gutter, then the sign the diff
            // line already carries.
            let prefix = format!("  {}", gutter.cell(cell.take()));
            body.push(vec![styled(&prefix, theme.muted), styled(&wrapped, color)]);
        }
    }
    body
}

/// How wide a diff can afford to number itself.
///
/// One gutter, or none. A second column carrying the old-side number was tried
/// and removed: it cost roughly ten columns of code on every row to restate
/// what the row's own `+`/`-` sign already says, and [`DiffRow::gutter`] picks
/// the side that is not redundant. At a narrow width the number goes before the
/// line it labels does.
fn gutter_for(rows: &[DiffRow], width: u16) -> Gutter {
    let columns = gutter_columns(rows);
    let single = Gutter::Single { columns };
    if columns > 0 && width.saturating_sub(single.columns()) >= MIN_GUTTERED_TEXT_COLUMNS {
        return single;
    }
    Gutter::None
}

/// Columns the gutter needs: enough for the widest number any row of this diff
/// shows, capped at [`MAX_GUTTER_COLUMNS`]. Zero when no row has a number at
/// all, which is what a diff with no usable hunk header degrades to.
fn gutter_columns(rows: &[DiffRow]) -> usize {
    rows.iter()
        .filter_map(DiffRow::gutter)
        .map(|number| str_width(&number.to_string()) as usize)
        .max()
        .unwrap_or(0)
        .min(MAX_GUTTER_COLUMNS)
}

/// Walk a unified diff, pairing every row with the line numbers it occupies.
///
/// `@@ -a,b +c,d @@` reseeds both counters; a `-` row consumes an old line, a
/// `+` row a new one, and a context row one of each. A row the walk cannot
/// account for — before any header, under a malformed one, or with a leading
/// byte that is not a diff sign — carries no number rather than a guessed one,
/// and does not advance the counters it could not read.
fn diff_rows(diff: &str) -> Vec<DiffRow> {
    let mut old: Option<usize> = None;
    let mut new: Option<usize> = None;
    diff.lines()
        .map(|text| {
            let text = text.to_owned();
            match text.as_bytes().first() {
                Some(b'@') => {
                    (old, new) = hunk_starts(&text);
                    DiffRow {
                        old: None,
                        new: None,
                        text,
                    }
                }
                Some(b'-') => DiffRow {
                    old: advance(&mut old),
                    new: None,
                    text,
                },
                Some(b'+') => DiffRow {
                    old: None,
                    new: advance(&mut new),
                    text,
                },
                Some(b' ') => DiffRow {
                    old: advance(&mut old),
                    new: advance(&mut new),
                    text,
                },
                _ => DiffRow {
                    old: None,
                    new: None,
                    text,
                },
            }
        })
        .collect()
}

/// Take the line `counter` points at and move it to the next one. A counter no
/// header has opened stays closed: an unaccounted row must not invent numbers
/// for the rows below it either.
fn advance(counter: &mut Option<usize>) -> Option<usize> {
    let at = *counter;
    *counter = counter.map(|number| number.saturating_add(1));
    at
}

/// The first old- and new-side line numbers a `@@ -a,b +c,d @@` header opens.
///
/// A side whose count is zero holds no lines — the engine writes `-1,0` for a
/// file it created, where git would write `-0,0` — so it opens no counter at
/// all rather than a number that names a line the old file never had.
fn hunk_starts(header: &str) -> (Option<usize>, Option<usize>) {
    let mut starts = (None, None);
    for token in header.split_whitespace() {
        if let Some(rest) = token.strip_prefix('-') {
            starts.0 = starts.0.or(hunk_start(rest));
        } else if let Some(rest) = token.strip_prefix('+') {
            starts.1 = starts.1.or(hunk_start(rest));
        }
    }
    starts
}

/// The starting line of one `start,count` half of a hunk header, or `None` when
/// it is unparsable or names an empty side. A bare `start` means one line.
fn hunk_start(token: &str) -> Option<usize> {
    let (start, count) = match token.split_once(',') {
        Some((start, count)) => (start, count.parse::<usize>().ok()?),
        None => (token, 1),
    };
    (count > 0).then(|| start.parse().ok()).flatten()
}

/// Lay out `output` as the result of tool `name` invoked with `args`.
///
/// `children` supplies what a subagent row's payloads cannot — the ordinal and
/// agent behind a bare `SubagentId`. It is empty for every other tool, and an
/// empty index is also the documented fallback: see [`subagent::ChildIndex`].
pub(crate) fn tool_view(
    name: &str,
    args: &str,
    output: &str,
    children: &subagent::ChildIndex,
) -> ToolView {
    if let Some(tool) = KnownTool::parse(name).filter(|tool| tool.is_subagent()) {
        return subagent_view(tool, name, args, output, children);
    }
    if matches!(
        KnownTool::parse(name),
        Some(KnownTool::BashOutput | KnownTool::BashKill)
    ) {
        return background_task_view(name, args, output, children);
    }
    match mutation_report(name, output) {
        Some(report) => {
            let stat = DiffStat {
                added: report.lines_added,
                removed: (!report.is_create()).then_some(report.lines_removed),
                diff_truncated: report.diff_truncated,
            };
            // The report's path, not the absolute one in `args`: the engine
            // writes it relative to the workspace, matching how the rail and
            // every other row name a file.
            let target = compact_call_target_with_output(name, args, output, children);
            let verb = call_verb(name).unwrap_or(name);
            ToolView {
                headline: format!("{verb} {}{}", report.path, stat.text()),
                target,
                stat: Some(stat),
                detail: None,
                body: Body::Diff(mutation_rows(&report)),
                budget: None,
                // A path plus a line stat has a length the filesystem already
                // bounds. Nothing to elide.
                target_elided: false,
                line_columns: None,
            }
        }
        None => {
            let listing = listing_result(name, output).and_then(ListingResult::rows);
            let (body, detail) = match listing {
                Some((rows, files_matched, truncated)) => {
                    let detail = listing_detail(rows.len(), files_matched, truncated);
                    (rows, Some(detail))
                }
                None => match plan_result(name, output).map(plan_body) {
                    Some((items, detail)) => {
                        let target = call_target(name, args, children);
                        return ToolView {
                            headline: call_label(name, args, children),
                            stat: None,
                            detail: Some(detail),
                            body: Body::TaskList(items),
                            budget: Some(MAX_TASK_BODY_LINES),
                            target_elided: target.is_elided(),
                            line_columns: None,
                            target,
                        };
                    }
                    None => (
                        output.lines().map(str::to_owned).collect(),
                        background_detail(name, output),
                    ),
                },
            };
            let target = call_target(name, args, children);
            ToolView {
                headline: call_label(name, args, children),
                stat: None,
                detail,
                body: Body::Opaque(body),
                budget: Some(if KnownTool::parse(name).is_some_and(KnownTool::is_plan) {
                    MAX_TASK_BODY_LINES
                } else {
                    MAX_TOOL_BODY_LINES
                }),
                // `headline` itself stays whole: it is what the *expanded*
                // block prints. The elision lives in the spans the cemented
                // renderer builds from `elided_target`, and this flag is what
                // tells that block it is holding something back.
                target_elided: target.is_elided(),
                // Only subagent report rows use the new column cap; ordinary
                // tool bodies keep their existing line-count policy.
                line_columns: None,
                target,
            }
        }
    }
}

/// A subagent call's view: a target drawn from both payloads, a detail drawn
/// from the result, and either the awaited child's summary or the raw output.
///
/// Its own branch rather than another `call_identity` key because no single
/// argument names these calls — `delegate`'s ordinal is in its *result*, and
/// three of the five are named by a count rather than by any field.
///
/// A row whose body is `None` did not recognize its output, which is the case
/// for a failed call — so the raw output stands, and the error text with it. A
/// row that did recognize it and has nothing to show renders no body at all,
/// rather than the envelope it just parsed.
fn subagent_view(
    tool: KnownTool,
    name: &str,
    args: &str,
    output: &str,
    children: &subagent::ChildIndex,
) -> ToolView {
    let row = subagent::row(tool, args, output, children);
    let body = row
        .body
        .unwrap_or_else(|| output.lines().map(str::to_owned).collect());
    // Verb and target, the way the cemented row renders them as spans — not
    // `call_label`'s `name(args)`, which would reintroduce the tool's own name
    // in the one place a reader looks for what happened.
    let verb = call_verb(name).unwrap_or(name);
    let named = row.target.text();
    ToolView {
        headline: if named.is_empty() {
            verb.to_owned()
        } else {
            format!("{verb} {named}")
        },
        stat: None,
        detail: row.detail,
        body: Body::Opaque(body),
        budget: Some(MAX_TOOL_BODY_LINES),
        target_elided: row.target.is_elided(),
        // `None` when the body is the raw output of a call this row did not
        // recognize: that text is an error message, and cutting it is how the
        // reason went missing in the first place.
        line_columns: row.line_columns,
        target: row.target,
    }
}

/// The rows a mutation's body holds.
///
/// A create drops the hunk headers: `@@ -1,0 +1,60 @@` locates a change inside
/// a file that existed, and for a file being brought into existence there is no
/// "before" for it to point into. Dropping them also makes the expand hint's
/// count agree with the `+60` in the headline, which counting a header row
/// would have put one out of step.
fn mutation_rows(report: &MutationReport) -> Vec<DiffRow> {
    let rows = diff_rows(&report.diff);
    if !report.is_create() {
        return rows;
    }
    rows.into_iter()
        .filter(|row| !is_hunk_header(&row.text))
        .collect()
}

fn is_hunk_header(line: &str) -> bool {
    line.starts_with('@')
}

/// Whether this call shows less than it holds: a body over its budget, or a
/// target the cemented headline had to elide.
///
/// Kept cheap — no body allocation — because it runs for every cemented item on
/// every frame (expand-ordinal numbering in `TranscriptView`, `/expand`
/// selection in `Screen`). `agrees_with_tool_view` pins it to `ToolView`.
///
/// Every branch here mirrors one in [`tool_view`]: the same budget, over the
/// same lines. A listing counts its rows rather than its serialized length, or
/// the `/expand` ordinals would number tools the renderer did not truncate.
pub(crate) fn is_truncated(
    name: &str,
    args: &str,
    output: &str,
    children: &subagent::ChildIndex,
) -> bool {
    // A subagent row's body is its awaited child's summary and its target is
    // drawn from both payloads and the child index, so none of the shortcuts
    // below can see what this block holds. Answered from the view it must
    // agree with instead: these calls are rare, and a wrong answer here
    // renumbers `/expand`.
    if KnownTool::parse(name).is_some_and(KnownTool::is_subagent) {
        return tool_view(name, args, output, children).is_truncated();
    }
    if matches!(
        KnownTool::parse(name),
        Some(KnownTool::BashOutput | KnownTool::BashKill)
    ) {
        return tool_view(name, args, output, children).is_truncated();
    }
    // The synthetic `/diff` report's truncation survives in the report (an
    // oversized baseline or an LCS that hit MAX_DIFF_LINES), so `diff` is the
    // one mutation this predicate answers true for while the headline flags it.
    if name == "diff" {
        return mutation_report("diff", output).is_some_and(|report| report.diff_truncated);
    }
    // A mutation renders its diff whole (`ToolView::budget` is `None`), so it
    // is never expandable: `/expand` would reprint the rows already on screen.
    // Whatever the engine cut is gone from the result entirely and no expansion
    // can recover it; the headline's ` (diff truncated)` is what says so.
    if mutation_report(name, output).is_some() {
        return false;
    }
    // The target is carried *inside* `args` — a JSON string value, or the raw
    // payload when there is nothing to parse — and JSON escaping only ever
    // makes the encoding wider than the value. So args within the column budget
    // cannot hold a target that exceeds it, and the common call skips the parse
    // this predicate would otherwise do on every cemented row, every frame.
    if str_width(args) > MAX_TARGET_COLUMNS && call_target(name, args, children).is_elided() {
        return true;
    }
    if let Some((rows, ..)) = listing_result(name, output).and_then(ListingResult::rows) {
        return rows.len() > MAX_TOOL_BODY_LINES;
    }
    // A plan counts its items for the same reason a listing counts its rows:
    // the body is one row per item, not one per line of the JSON it arrived in.
    if let Some(report) = plan_result(name, output) {
        return report.items.len() > MAX_TASK_BODY_LINES;
    }
    output.lines().count() > MAX_TOOL_BODY_LINES
}

/// The children this call names by id, or none when it is not a subagent call.
///
/// Name-keyed like the rest of this module's API, so a caller holding a
/// `(name, args, output)` triple can ask what the row will need joined without
/// knowing which tools have children at all.
pub(crate) fn named_children(name: &str, args: &str, output: &str) -> Vec<String> {
    KnownTool::parse(name)
        .filter(|tool| tool.is_subagent())
        .map(|tool| subagent::named_children(tool, args, output))
        .unwrap_or_default()
}

/// How a tool invocation reads while it is still running. Tools that pass a
/// structured payload — an `edit_file` `args` carries the replacement text —
/// show the one field that identifies the call; every other tool shows its
/// arguments verbatim.
pub(crate) fn call_label(name: &str, args: &str, children: &subagent::ChildIndex) -> String {
    format!("{name}({})", call_target(name, args, children).text())
}

/// Summarize a shell command for the one-line activity rail.
///
/// This is presentation-only. The original argument payload is still stored
/// on the activity call and is what the expanded view renders.
pub(crate) fn shell_summary(command: &str) -> String {
    // The compact rail is a single physical row. Preserve the command's
    // meaning in its expanded payload, but flatten source newlines before the
    // presentation-only summary reaches row truncation.
    let flattened = command.replace(['\n', '\r'], " ");
    let mut command = flattened.trim_start();
    while let Some(rest) = command.strip_prefix("cd ") {
        let Some(separator) = find_unquoted(rest, "&&") else {
            break;
        };
        command = rest[separator + 2..].trim_start();
    }

    if let Some(pipe) = find_unquoted(command, "|") {
        command = command[..pipe].trim_end();
    }
    elide_quoted_arguments(command)
}

/// Find an unquoted shell token without pretending to parse shell syntax.
fn find_unquoted(text: &str, token: &str) -> Option<usize> {
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if let Some(open) = quote {
            if character == open {
                quote = None;
            }
            continue;
        }
        if matches!(character, '\'' | '"') {
            quote = Some(character);
        } else if text[index..].starts_with(token) {
            return Some(index);
        }
    }
    None
}

/// Replace oversized quoted argument bodies with one visible ellipsis.
fn elide_quoted_arguments(text: &str) -> String {
    const QUOTED_ARGUMENT_LIMIT: u16 = 30;
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let Some((offset, quote)) = text[cursor..]
            .char_indices()
            .find(|(_, character)| matches!(character, '\'' | '"'))
        else {
            result.push_str(&text[cursor..]);
            break;
        };
        let start = cursor + offset;
        result.push_str(&text[cursor..start]);
        let body_start = start + quote.len_utf8();
        let Some(end_offset) = find_closing_quote(&text[body_start..], quote) else {
            result.push_str(&text[start..]);
            break;
        };
        let end = body_start + end_offset;
        let body = &text[body_start..end];
        if str_width(body) > QUOTED_ARGUMENT_LIMIT {
            result.push('…');
        } else {
            result.push_str(&text[start..=end]);
        }
        cursor = end + quote.len_utf8();
    }
    result
}

fn find_closing_quote(text: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    for (index, character) in text.char_indices() {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == quote {
            return Some(index);
        }
    }
    None
}

/// The compact rail's target, given the call's result as well as its arguments.
///
/// A mutation's arguments carry whatever path the model wrote, commonly an
/// absolute one; its *report* carries the same path already stripped of the
/// workspace root by the engine. Preferring the report keeps a file at the
/// workspace root reading as `fibonacci.ts` rather than as a row spent entirely
/// on the worktree directory it lives in.
pub(crate) fn compact_call_target_with_output(
    name: &str,
    args: &str,
    output: &str,
    children: &subagent::ChildIndex,
) -> CallTarget {
    // The one caller that has a subagent call's *result* in hand, so the one
    // place the rail can name the ordinal the result assigned. `call_target`
    // below sees only the arguments and renders the in-flight form.
    if let Some(tool) = KnownTool::parse(name).filter(|tool| tool.is_subagent()) {
        return subagent::row(tool, args, output, children).target;
    }
    if let Some(report) = mutation_report(name, output)
        && !report.path.trim().is_empty()
    {
        let (directory, file) = split_path(report.path);
        return CallTarget {
            directory,
            name: file,
            scope: String::new(),
        };
    }
    compact_call_target(name, args, children)
}

/// The raw shell command a call was made with, before any summarizing.
/// The expansion shows argv in full; only the rail elides it.
pub(crate) fn shell_command(name: &str, args: &str) -> Option<String> {
    if KnownTool::parse(name) != Some(KnownTool::Bash) {
        return None;
    }
    #[derive(Deserialize)]
    struct BashArgs {
        command: Option<String>,
    }
    serde_json::from_str::<BashArgs>(args)
        .ok()
        .and_then(|parsed| parsed.command)
        .filter(|command| !command.trim().is_empty())
}

/// The compact rail's target. Shell commands are summarized, while ordinary
/// targets keep the same parser as the full transcript.
pub(crate) fn compact_call_target(
    name: &str,
    args: &str,
    children: &subagent::ChildIndex,
) -> CallTarget {
    if KnownTool::parse(name) == Some(KnownTool::Bash)
        && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(args)
        && let Some(command) = parsed.get("command").and_then(serde_json::Value::as_str)
    {
        return CallTarget {
            directory: String::new(),
            name: shell_summary(command),
            scope: background_scope(&parsed),
        };
    }
    call_target(name, args, children)
}

/// What identifies a call, split into the parts the transcript inks
/// differently.
///
/// One green row per call made every completed call look equally important and
/// buried the one word that distinguishes them. The split is what lets the
/// renderer mute the shared context and light the part that differs — the file,
/// the pattern, the command — without the renderer having to know how any tool
/// names its arguments.
#[derive(Debug, Default, PartialEq, Eq)]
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
    /// Whether this call names nothing — a known tool whose identifying key was
    /// absent from its arguments. Callers use it to drop the gap that would
    /// otherwise separate a verb from a target that is not there.
    pub(crate) fn is_empty(&self) -> bool {
        self.directory.is_empty() && self.name.is_empty() && self.scope.is_empty()
    }

    /// The whole target as one string, for the places that render it in a
    /// single ink: `name(target)` labels and the live spinner rows.
    pub(crate) fn text(&self) -> String {
        format!("{}{}{}", self.directory, self.name, self.scope)
    }

    /// The target without its directory, for a group's target list.
    pub(crate) fn short(&self) -> String {
        format!("{}{}", self.name, self.scope)
    }

    /// The bounded path form used by compact activity rows, relative to the
    /// workspace root when the call names a path inside it.
    ///
    /// A model may pass an absolute path, and under a worktree the root can be
    /// most of it: `/Users/…/worktrees/pluto-feat-ux_tool_call_reasoning_activity`
    /// is 58 columns carrying no information, since every path in the session
    /// shares it. Stripping the root first means the tail heuristic below only
    /// has to shorten paths that are genuinely deep.
    pub(crate) fn activity_text_in(&self, workspace_root: Option<&Path>) -> String {
        let Some(root) = workspace_root else {
            return self.activity_text();
        };
        let joined = format!("{}{}", self.directory, self.name);
        let Ok(relative) = Path::new(&joined).strip_prefix(root) else {
            return self.activity_text();
        };
        // The root itself relativizes to an empty path; name it rather than
        // rendering a bare scope with no target.
        let relative = relative.to_string_lossy();
        let target = if relative.is_empty() {
            ".".to_owned()
        } else {
            relative.into_owned()
        };
        format!("{target}{}", self.scope)
    }

    /// The bounded path form used by compact activity rows: two directory
    /// components plus the basename, with search scopes retained.
    pub(crate) fn activity_text(&self) -> String {
        let target = if self.directory.is_empty() {
            self.name.clone()
        } else {
            path_tail(format!("{}{}", self.directory, self.name))
        };
        format!("{target}{}", self.scope)
    }

    /// The target as a cemented row shows it: the whole thing cut to
    /// [`MAX_TARGET_COLUMNS`].
    ///
    /// The three parts are charged in the order they are worth keeping. `scope`
    /// is a short qualifier and is never cut. `name` — the identifying part,
    /// and the one that grows without bound — takes what is left. The directory
    /// gets the remainder and loses its *front*, since the columns nearest the
    /// basename are the ones that place it: `…/ui/components/mod.rs` still says
    /// where the file is, while a path cut at the other end says only that it
    /// started at the root.
    pub(crate) fn elided(&self) -> CallTarget {
        let (name, _) = elide(&self.name, self.name_budget());
        let (directory, _) = elide_front(&self.directory, self.directory_budget(&name));
        CallTarget {
            directory,
            name,
            scope: self.scope.clone(),
        }
    }

    /// Whether [`CallTarget::elided`] drops text from this target. The
    /// width-free half of the truncation predicate (see [`is_truncated`]).
    pub(crate) fn is_elided(&self) -> bool {
        let (name, cut) = elide(&self.name, self.name_budget());
        cut || str_width(&self.directory) > self.directory_budget(&name)
    }

    /// Columns left for `name` once the scope it carries is paid for.
    fn name_budget(&self) -> u16 {
        MAX_TARGET_COLUMNS.saturating_sub(str_width(&self.scope))
    }

    /// Columns left for the directory once the parts it introduces are paid
    /// for. Takes the already-elided `name`, so a cut basename hands its
    /// savings back to the path rather than stranding them.
    fn directory_budget(&self, name: &str) -> u16 {
        self.name_budget().saturating_sub(str_width(name))
    }
}

/// `text` cut to `columns` display columns, `…` standing in for what was
/// dropped. The flag says whether anything was.
///
/// Cuts on a character boundary and charges each character its display width,
/// so a target of CJK or emoji lands on the same column as an ASCII one instead
/// of overrunning the row it was supposed to fit.
fn elide(text: &str, columns: u16) -> (String, bool) {
    if str_width(text) <= columns {
        return (text.to_owned(), false);
    }
    // The ellipsis occupies the last column of the budget.
    let budget = columns.saturating_sub(1);
    let mut cut = String::new();
    let mut used = 0u16;
    for character in text.chars() {
        let width = char_width(character);
        if used + width > budget {
            break;
        }
        cut.push(character);
        used += width;
    }
    cut.push('…');
    (cut, true)
}

/// [`elide`] from the other end: the *tail* of `text` kept, `…` standing in for
/// the front. For a path, where the columns next to the basename are the ones
/// that place it.
fn elide_front(text: &str, columns: u16) -> (String, bool) {
    if str_width(text) <= columns {
        return (text.to_owned(), false);
    }
    let budget = columns.saturating_sub(1);
    let mut kept = String::new();
    let mut used = 0u16;
    for character in text.chars().rev() {
        let width = char_width(character);
        if used + width > budget {
            break;
        }
        kept.push(character);
        used += width;
    }
    // Built back-to-front, so the kept tail comes out reversed.
    let mut cut = String::from('…');
    cut.extend(kept.chars().rev());
    (cut, true)
}

/// How one known tool names the thing it acts on.
///
/// Deliberately per-tool rather than one struct with serde aliases. The alias
/// form treated `absolute_path`, `pattern` and `command` as interchangeable
/// names for a single field, which is wrong twice over: `search_files` has its
/// own `path` argument naming the directory to search *under* while its
/// `pattern` is what identifies the call, so a shared `path` alias would have
/// named the wrong one; and a key no tool declares silently produced "no
/// target" rather than a miss anyone could see.
struct Identity {
    /// Argument keys that may hold the identifying value, in priority order.
    keys: &'static [&'static str],
    /// Whether the value is a filesystem path, and so splits at the last `/`.
    /// A search pattern or a shell command may contain a slash without anything
    /// before it being a directory.
    is_path: bool,
    /// What the call names when the key is absent, for the one tool whose
    /// target is genuinely optional.
    default: Option<&'static str>,
}

/// The identity of a tool this CLI knows, or `None` for an opaque one.
fn call_identity(name: &str) -> Option<Identity> {
    const PATH_KEYS: &[&str] = &["absolute_path", "path"];
    let identity = match KnownTool::parse(name)? {
        KnownTool::ReadFile | KnownTool::WriteFile | KnownTool::EditFile => Identity {
            keys: PATH_KEYS,
            is_path: true,
            default: None,
        },
        // `/diff` names no actual file the way the fs tools do — its target is
        // the report's workspace-relative path, which the mutation branch
        // already reads. Treated as a path so a bare output falls back cleanly.
        KnownTool::Diff => Identity {
            keys: PATH_KEYS,
            is_path: true,
            default: None,
        },
        // The one tool whose path is optional: omitting it means the workspace
        // root, which is what `.` names.
        KnownTool::ListDirectory => Identity {
            keys: PATH_KEYS,
            is_path: true,
            default: Some("."),
        },
        KnownTool::SearchFiles => Identity {
            keys: &["pattern"],
            is_path: false,
            default: None,
        },
        KnownTool::Bash => Identity {
            keys: &["command"],
            is_path: false,
            default: None,
        },
        KnownTool::BashOutput | KnownTool::BashKill => Identity {
            keys: &["task_id"],
            is_path: false,
            default: Some("background jobs"),
        },
        // No identifying argument at all: the call's payload *is* the list, and
        // the list is what the body renders. An empty key set renders the verb
        // alone, which is the whole headline a plan update needs.
        KnownTool::UpdatePlan => Identity {
            keys: &[],
            is_path: false,
            default: None,
        },
        // Not reached: [`call_target`] answers for the subagent tools before it
        // consults an identity, because no single argument names them — a
        // `delegate` row is its agent and title, and three of the five are
        // named by a count taken from the result. Kept as an empty key set so
        // that a future caller reaching here degrades to the verb alone rather
        // than to `whole(args)`, which for `delegate` is the entire prompt.
        KnownTool::Delegate
        | KnownTool::SubagentSend
        | KnownTool::SubagentStatus
        | KnownTool::SubagentResult
        | KnownTool::SubagentCancel => Identity {
            keys: &[],
            is_path: false,
            default: None,
        },
    };
    Some(identity)
}

/// The one field of `args` that identifies a call — the path it touches, the
/// pattern it looks for, the command it runs. Shared by the individual call
/// label and by a group's target list, so both name a call the same way.
///
/// A known tool whose identifying key is missing renders with *no* target: the
/// verb alone. Falling back to the raw `args` payload would put
/// `{"path": "src/ui/view.rs"}` in a headline the moment a caller keys the
/// path differently — JSON in a transcript, and unbounded JSON at that. An
/// opaque tool still shows its args, because for a tool with no known shape the
/// arguments *are* the only description of the call.
pub(crate) fn call_target(name: &str, args: &str, children: &subagent::ChildIndex) -> CallTarget {
    let whole = |text: &str| CallTarget {
        directory: String::new(),
        name: text.to_owned(),
        scope: String::new(),
    };
    // One definition of what names a subagent call, shared with the cemented
    // row below. The rail and the transcript therefore cannot disagree, and
    // `prompt` and `text` are excluded in one place rather than two. The
    // result is not available here, so an ordinal from the *result* is not
    // either — what this produces is the in-flight form of the same row, which
    // is still joined to `children` because a send or a cancel names its child
    // in the arguments.
    if let Some(tool) = KnownTool::parse(name).filter(|tool| tool.is_subagent()) {
        return subagent::row(tool, args, "", children).target;
    }
    let Some(identity) = call_identity(name) else {
        return whole(args);
    };
    let empty = CallTarget {
        directory: String::new(),
        name: String::new(),
        scope: String::new(),
    };
    // Args that are not JSON at all — an older transcript, a hand-built call —
    // are already a bare value, so they are the target. Only a well-formed
    // payload whose identifying key is missing renders as nothing: that is the
    // case where showing the args would be showing JSON.
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(args) else {
        return whole(args);
    };
    if let Some(text) = parsed.as_str() {
        return whole(text);
    }
    let value = identity
        .keys
        .iter()
        .find_map(|key| parsed.get(key).and_then(serde_json::Value::as_str))
        .map(str::to_owned)
        .or_else(|| identity.default.map(str::to_owned));
    let Some(value) = value.filter(|value| !value.trim().is_empty()) else {
        return empty;
    };
    let value = if matches!(
        KnownTool::parse(name),
        Some(KnownTool::BashOutput | KnownTool::BashKill)
    ) {
        short_task_id(&value)
    } else {
        value
    };
    let (directory, value) = if identity.is_path {
        split_path(value)
    } else {
        (String::new(), value)
    };
    CallTarget {
        directory,
        name: value,
        scope: if KnownTool::parse(name) == Some(KnownTool::Bash) {
            background_scope(&parsed)
        } else {
            parsed
                .get("glob")
                .and_then(serde_json::Value::as_str)
                .map_or_else(String::new, |glob| format!(" in {glob}"))
        },
    }
}

fn background_scope(parsed: &serde_json::Value) -> String {
    if parsed
        .get("run_in_background")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        " · background".to_owned()
    } else {
        String::new()
    }
}

/// A short status summary beside a background control call's target. Only
/// well-formed JSON with a string `status` qualifies; anything else keeps the
/// raw output body and no detail rather than inventing a state.
fn short_task_id(raw: &str) -> String {
    if let Some(hex) = raw.strip_prefix("bg_")
        && hex.len() == 32
        && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        format!("bg_{}", &hex[..8])
    } else {
        raw.to_owned()
    }
}

fn clean_output_line(line: &str) -> String {
    pluto_tui::render::strip_ansi(line)
        .chars()
        .map(|ch| if ch == '\t' { ' ' } else { ch })
        .filter(|ch| !ch.is_control())
        .collect()
}

fn background_detail(name: &str, output: &str) -> Option<String> {
    if !matches!(
        KnownTool::parse(name),
        Some(KnownTool::BashOutput | KnownTool::BashKill)
    ) {
        return None;
    }
    let parsed = serde_json::from_str::<serde_json::Value>(output).ok()?;
    let status = parsed.get("status")?.as_str()?;
    let mut detail = status.to_owned();
    if let Some(code) = parsed.get("exit_code").and_then(serde_json::Value::as_i64) {
        detail.push_str(&format!(" · exit {code}"));
    } else if let Some(signal) = parsed.get("signal").and_then(serde_json::Value::as_i64) {
        detail.push_str(&format!(" · signal {signal}"));
    }
    Some(detail)
}

/// Presentation-only view for background companion results. The model receives
/// the full cursor JSON, but the reader wants the command's lines or the job
/// status — never pagination offsets, and never raw JSON for `bash_kill`.
fn background_task_view(
    name: &str,
    args: &str,
    output: &str,
    children: &subagent::ChildIndex,
) -> ToolView {
    let target = call_target(name, args, children);
    let verb = call_verb(name).unwrap_or(name);
    let named = target.text();
    let headline = if target.is_empty() {
        verb.to_owned()
    } else {
        format!("{verb} {named}")
    };

    let recognized = serde_json::from_str::<serde_json::Value>(output)
        .ok()
        .and_then(|parsed| {
            if let Some(tasks) = parsed.get("tasks").and_then(serde_json::Value::as_array) {
                let total = parsed
                    .get("total_count")
                    .and_then(serde_json::Value::as_u64)
                    .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
                    .unwrap_or(tasks.len());
                let active = tasks
                    .iter()
                    .filter(|task| {
                        matches!(
                            task.get("status").and_then(serde_json::Value::as_str),
                            Some("running" | "cancelling")
                        )
                    })
                    .count();
                let detail = if total == 0 {
                    "0 jobs".to_string()
                } else if tasks.len() < total {
                    // Byte-budget trimming hid rows from `tasks`, so the active
                    // count of those unseen jobs is unknown here.
                    format!("{total} total · {} shown", tasks.len())
                } else {
                    format!("{total} total · {active} active")
                };
                let lines = tasks
                    .iter()
                    .map(|task| {
                        let id = task
                            .get("task_id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        let status = task
                            .get("status")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("unknown");
                        let preview = task
                            .get("command_preview")
                            .and_then(serde_json::Value::as_str)
                            .map(clean_output_line)
                            .unwrap_or_default();
                        if id.is_empty() {
                            status.to_owned()
                        } else if preview.is_empty() {
                            format!("{} · {status}", short_task_id(id))
                        } else {
                            format!("{} · {status} · {preview}", short_task_id(id))
                        }
                    })
                    .collect::<Vec<_>>();
                return Some((Some(detail), lines));
            }
            parsed.get("status").and_then(serde_json::Value::as_str)?;
            let lines = if KnownTool::parse(name) == Some(KnownTool::BashOutput) {
                let mut lines = Vec::new();
                for key in ["stdout", "stderr"] {
                    if let Some(text) = parsed.get(key).and_then(serde_json::Value::as_str) {
                        lines.extend(text.lines().map(clean_output_line));
                    }
                }
                lines
            } else {
                // bash_kill is a status summary in the headline/detail alone.
                Vec::new()
            };
            Some((background_detail(name, output), lines))
        });

    // Unrecognized payload (e.g. a tool error) still uses the verb+target
    // headline so collapsed rows and `/expand` headers name the same thing.
    let (detail, body_lines) =
        recognized.unwrap_or_else(|| (None, output.lines().map(str::to_owned).collect()));
    let target_elided = target.is_elided();
    ToolView {
        headline,
        target,
        stat: None,
        detail,
        body: Body::Opaque(body_lines),
        budget: Some(MAX_TOOL_BODY_LINES),
        target_elided,
        line_columns: None,
    }
}

fn split_path(path: String) -> (String, String) {
    match path.rfind('/') {
        Some(at) if at + 1 < path.len() => (path[..=at].to_owned(), path[at + 1..].to_owned()),
        _ => (String::new(), path),
    }
}

/// Keep the basename and the two directory components immediately before it.
/// Calling split_path repeatedly keeps path handling identical to the full
/// transcript's target parser.
fn path_tail(path: String) -> String {
    let (directory, basename) = split_path(path);
    if directory.is_empty() {
        return basename;
    }
    let directory = directory.trim_end_matches('/').to_owned();
    let (parent, last_directory) = split_path(directory);
    if parent.is_empty() || last_directory.is_empty() {
        return format!("{last_directory}/{basename}");
    }
    let parent = parent.trim_end_matches('/').to_owned();
    let (_, second_last_directory) = split_path(parent);
    if second_last_directory.is_empty() {
        format!("{last_directory}/{basename}")
    } else {
        format!("{second_last_directory}/{last_directory}/{basename}")
    }
}

fn mutation_report(name: &str, output: &str) -> Option<MutationReport> {
    if !KnownTool::parse(name).is_some_and(KnownTool::is_mutation) {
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
    use pluto_tui::render::Span;
    use pluto_tui::text::row_text;

    // Unjoined forms of the four entry points that take a child index, for
    // the tests below that assert on tools having no child to join. Each
    // shadows the glob-imported original and forwards to it, so there is one
    // implementation and the empty index these pass is the same fallback a
    // production row takes when a child's records are unavailable.
    //
    // Subagent rows are asserted against a populated index, not these.
    fn tool_view(name: &str, args: &str, output: &str) -> ToolView {
        super::tool_view(name, args, output, &subagent::ChildIndex::default())
    }

    fn is_truncated(name: &str, args: &str, output: &str) -> bool {
        super::is_truncated(name, args, output, &subagent::ChildIndex::default())
    }

    fn call_target(name: &str, args: &str) -> CallTarget {
        super::call_target(name, args, &subagent::ChildIndex::default())
    }

    fn call_label(name: &str, args: &str) -> String {
        super::call_label(name, args, &subagent::ChildIndex::default())
    }

    /// [`KnownTool`] restates wire names the engine owns — it exposes no
    /// tool-name type to reuse — so a rename there is silent here: rows degrade
    /// to the opaque `Used name(args)` form, which still renders plausibly.
    ///
    /// `strum::EnumIter` keeps this covering new variants automatically.
    #[test]
    fn every_known_tool_exists_in_the_engine_registry() {
        use strum::IntoEnumIterator;

        let root = pluto_engine::tools::build_registry();
        let mut registered = root.exposed_tool_names(|_| true);
        // The subagent tools are registered by `register_tools`, which needs a
        // live host, so `build_registry` does not contain them. Their names are
        // published as constants that each `Named::name()` returns, and the
        // engine's own registration test pins that array against a built
        // registry — so this is the same cross-check by one more hop, not a
        // weakening of it.
        registered.extend(
            pluto_engine::tools::subagent::SUBAGENT_TOOL_NAMES
                .iter()
                .map(|name| (*name).to_string()),
        );
        for tool in KnownTool::iter() {
            // `/diff` is synthetic (a transcript-only name), so there is no
            // engine registry entry to pin against; the rest must round-trip.
            if tool == KnownTool::Diff {
                continue;
            }
            let name: &'static str = tool.into();
            assert!(
                registered.iter().any(|known| known == name),
                "{tool:?} claims the wire name {name:?}, which the engine does not register: \
                 {registered:?}"
            );
            // And the name round-trips back to the same variant, so the
            // `serialize_all` spelling matches what `parse` accepts.
            assert_eq!(KnownTool::parse(name), Some(tool));
        }
    }

    /// The volatile tool label must use only its classified name and count.
    /// This test covers every known vocabulary branch plus the opaque fallback,
    /// so a new known tool cannot silently inherit misleading generic wording.
    #[test]
    fn running_activity_summaries_are_semantic_and_argument_free() {
        let expected = [
            ("read_file", 1, "reading a file"),
            ("read_file", 3, "reading 3 files"),
            ("search_files", 1, "searching project files"),
            ("search_files", 2, "running 2 searches"),
            ("list_directory", 1, "listing a directory"),
            ("list_directory", 2, "listing 2 directories"),
            ("edit_file", 1, "editing a file"),
            ("edit_file", 2, "editing 2 files"),
            ("write_file", 1, "writing a file"),
            ("write_file", 2, "writing 2 files"),
            ("bash", 1, "running a command"),
            ("bash", 2, "running 2 commands"),
            ("diff", 1, "checking changes"),
            ("diff", 2, "checking 2 changes"),
            ("mcp_secret_command", 1, "using a tool"),
            ("delegate", 1, "delegating to a subagent"),
            ("delegate", 2, "delegating to 2 subagents"),
            ("subagent_status", 1, "checking subagents"),
            ("subagent_status", 2, "checking subagents (2 times)"),
            ("subagent_send", 1, "steering a subagent"),
            ("subagent_send", 2, "steering 2 subagents"),
            ("subagent_result", 1, "collecting subagent results"),
            (
                "subagent_result",
                2,
                "collecting subagent results (2 times)",
            ),
            ("subagent_cancel", 1, "cancelling subagents"),
            ("subagent_cancel", 2, "cancelling subagents (2 times)"),
            ("mcp_secret_command", 2, "using 2 tools"),
        ];
        for (name, count, summary) in expected {
            assert_eq!(
                running_activity_summary(name, count),
                summary,
                "{name} x {count}"
            );
        }
    }

    /// The two things a subagent body must get right, which the row shapes
    /// alone do not state: a recognized envelope never renders as the body,
    /// and an unrecognized one always does — that is where a failure's message
    /// lives.
    #[test]
    fn a_subagent_body_shows_an_error_but_never_the_envelope_it_parsed() {
        let args = r#"{"agent":"reviewer","prompt":"p","mode":"spawn"}"#;
        let envelope = r#"{"id":"sa_0","ordinal":2,"outcome":null}"#;
        let spawned = tool_view("delegate", args, envelope);
        assert_eq!(spawned.len(), 0);
        assert!(!spawned.is_truncated());

        let failed = tool_view(
            "delegate",
            args,
            "DetachedUnavailable: detached delegation is not available",
        );
        assert_eq!(failed.len(), 1);
        let body = failed
            .collapsed_rows(120, &Theme::dark())
            .iter()
            .map(|row| row_text(row))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(body.contains("DetachedUnavailable"), "{body}");
    }

    /// `/diff` blocks reuse the mutation renderer: a `Changed` headline over a
    /// colored, numbered diff body, with the engine's truncation flag tracked
    /// by the cheap predicate (unlike ordinary mutations, whose truncation is
    /// purely the headline).
    #[test]
    fn the_diff_name_renders_as_a_mutation_and_tracks_engine_truncation() {
        let view = tool_view("diff", "{}", &report("a\n-b\n+B", true));
        assert!(view.headline.contains("Changed"), "{}", view.headline);
        assert!(is_truncated("diff", "{}", &report("a\n-b\n+B", true)));
        assert!(!is_truncated("diff", "{}", &report("a\n-b\n+B", false)));
        // An ordinary mutation stays a whole-body render; only the diff report
        // carries engine truncation forward.
        assert!(!is_truncated("edit_file", "{}", &report("a\n-b\n+B", true)));
    }

    /// The body's rendered rows as plain text, gutter included.
    fn body(view: &ToolView, width: u16) -> Vec<String> {
        view.rows(view.len(), width, &Theme::dark())
            .iter()
            .map(|row| row_text(row))
            .collect()
    }

    /// The rendered body of an `edit_file` whose report carries `diff`.
    fn diff_body(diff: &str, width: u16) -> Vec<String> {
        body(&tool_view("edit_file", "{}", &report(diff, false)), width)
    }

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
    fn mutation_results_render_as_a_verb_and_path_over_diff_lines() {
        let view = tool_view(
            "edit_file",
            "{}",
            &report("@@ -1,2 +1,3 @@\n a\n-b\n+B\n+c", false),
        );
        assert_eq!(view.headline, "Edited src/main.rs +2 -1");
        assert_eq!(view.len(), 5);
        assert!(!view.is_truncated());

        let theme = Theme::dark();
        let rendered = view.rows(view.len(), 40, &theme);
        let color = |span: &Span| match span {
            Span::Styled { style, .. } => style.foreground.unwrap(),
            other => panic!("expected styled span, got {other:?}"),
        };
        // Every row is a muted gutter span followed by the line in its own ink:
        // the numbers are scaffolding and must not read as part of the diff.
        assert!(
            rendered.iter().all(|row| row.len() == 2),
            "expected gutter + text per row: {rendered:?}"
        );
        assert!(
            rendered.iter().all(|row| color(&row[0]) == theme.muted),
            "gutter must stay muted: {rendered:?}"
        );
        let colors: Vec<_> = rendered.iter().map(|row| color(&row[1])).collect();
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

    /// The gutter is the reader's map back into the file: a deletion names the
    /// line it removed from the old file, an insertion and a context line name
    /// where they sit in the new one, and the hunk header names nothing.
    #[test]
    fn a_diff_row_is_numbered_by_the_side_its_sign_belongs_to() {
        assert_eq!(
            diff_body("@@ -10,3 +10,4 @@\n a\n-b\n+B\n+c\n d", 40),
            vec![
                "     @@ -10,3 +10,4 @@",
                "  10  a",
                "  11 -b",
                "  11 +B",
                "  12 +c",
                "  13  d",
            ]
        );
    }

    /// Both counters reset at every header, so a second hunk numbers from where
    /// its own header says — not from where the first one left off.
    #[test]
    fn each_hunk_header_reseeds_both_counters() {
        assert_eq!(
            diff_body("@@ -1,2 +1,2 @@\n a\n-b\n+B\n@@ -40,2 +40,2 @@\n x\n+y", 40),
            vec![
                "     @@ -1,2 +1,2 @@",
                "   1  a",
                "   2 -b",
                "   2 +B",
                "     @@ -40,2 +40,2 @@",
                "  40  x",
                "  41 +y",
            ]
        );
    }

    /// An imbalanced hunk is the case a single shared counter would get wrong:
    /// after two deletions and one insertion the two sides are two apart, and
    /// the context line below has to show the *new* number.
    #[test]
    fn old_and_new_diverge_across_an_imbalanced_hunk() {
        assert_eq!(
            diff_body("@@ -5,5 +5,3 @@\n a\n-b\n-c\n-d\n+B\n e", 40),
            vec![
                "    @@ -5,5 +5,3 @@",
                "  5  a",
                "  6 -b",
                "  7 -c",
                "  8 -d",
                "  6 +B",
                "  7  e",
            ]
        );
    }

    /// A create's `@@ -1,0 +1,n @@` names an old side with no lines in it. The
    /// old counter stays closed rather than opening on a line the old file
    /// never had — nothing shows it today, but a stray `-` row must not either.
    #[test]
    fn an_empty_side_opens_no_counter() {
        assert_eq!(
            diff_body("@@ -1,0 +1,2 @@\n+a\n+b\n-x", 40),
            vec!["    @@ -1,0 +1,2 @@", "  1 +a", "  2 +b", "    -x",]
        );
    }

    /// Diff text the walk cannot account for — no header at all, or one it
    /// cannot parse — degrades to blank gutters instead of guessing. With no
    /// row numbered anywhere, the column costs the body nothing.
    #[test]
    fn unaccounted_rows_degrade_to_a_blank_gutter() {
        assert_eq!(diff_body(" a\n-b\n+c", 40), vec!["   a", "  -b", "  +c"]);
        assert_eq!(
            diff_body("@@ garbage @@\n a\n+c", 40),
            vec!["  @@ garbage @@", "   a", "  +c"]
        );
        // A half-readable header numbers the side it could read, and leaves the
        // other blank.
        assert_eq!(
            diff_body("@@ -x,y +7,1 @@\n-b\n+c", 40),
            vec!["    @@ -x,y +7,1 @@", "    -b", "  7 +c"]
        );
    }

    /// A wrapped line's continuation rows carry a blank gutter: repeating the
    /// number would claim the same source line starts twice.
    #[test]
    fn wrapped_continuation_rows_carry_a_blank_gutter() {
        let long = format!("+{}", "x".repeat(30));
        assert_eq!(
            diff_body(&format!("@@ -1,1 +1,1 @@\n{long}\n+tail"), 20),
            vec![
                "    @@ -1,1 +1,1 @@",
                "  1 +xxxxxxxxxxxxxxxxx",
                "    xxxxxxxxxxxxx",
                "  2 +tail",
            ]
        );
    }

    /// The gutter is not worth the line it labels: at a width where numbering
    /// would shred every row, the body renders exactly as it did before.
    #[test]
    fn a_width_too_narrow_for_numbering_drops_the_gutter() {
        let diff = "@@ -1000,1 +1000,1 @@\n+abcdefgh";
        // Four columns of gutter plus a space would leave seven for the text.
        assert_eq!(diff_body(diff, 12).last().unwrap(), "  +abcdefgh");
        // Give the text room and the number is affordable again.
        assert_eq!(diff_body(diff, 20).last().unwrap(), "  1000 +abcdefgh");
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
        assert!(!is_truncated("edit_file", "{}", &output));
        // The same line count as plain output would already be truncated.
        assert!(is_truncated("bash", "{}", diff.trim_end()));
    }

    #[test]
    fn non_report_output_falls_back_to_the_opaque_form() {
        // An `edit_file` that failed returns its error string, not a report.
        let view = tool_view(
            "edit_file",
            r#"{"absolute_path":"/w/a.rs"}"#,
            "edits[0]: old_text not found",
        );
        assert_eq!(view.headline, "edit_file(/w/a.rs)");
        assert_eq!(body(&view, 40), vec!["  edits[0]: old_text not found"]);
        assert_eq!(view.budget, Some(MAX_TOOL_BODY_LINES));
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
        // Unparsable fs args are not JSON, so they are already a bare value and
        // degrade to it rather than vanishing.
        assert_eq!(call_label("edit_file", "{partial"), "edit_file({partial)");
        // A well-formed payload with no identifying key shows no target at all.
        // Falling back to the payload here is what put a literal
        // `{"path": "src/ui/view.rs"}` in a transcript headline the moment a
        // caller keyed the path differently: valid JSON, so the parse
        // succeeded, and the raw object went straight to the screen.
        assert_eq!(call_label("read_file", "{}"), "read_file()");
        assert_eq!(
            call_label("read_file", r#"{"path":"src/ui/view.rs"}"#),
            "read_file(src/ui/view.rs)",
            "a path under a different key is still a path"
        );
        // `search_files` is why the keys are per-tool rather than shared serde
        // aliases: its own `path` argument is the directory to search under,
        // and the pattern is what identifies the call.
        assert_eq!(
            call_label("search_files", r#"{"pattern":"fn main","path":"src"}"#),
            "search_files(fn main)"
        );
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

    /// A lone call and a collapsed group speak with one voice. Bash and the two
    /// mutations are styled as verbs even though neither collapses into a
    /// group: naming an *action* is a separate question from grouping, and
    /// conflating them left `edit_file(path)` as the one row that named a tool.
    ///
    /// Only a tool the CLI has no vocabulary for falls back to its own name.
    #[test]
    fn completed_call_labels_cover_every_tool_with_a_verb() {
        assert_eq!(call_verb("read_file"), Some("Read"));
        assert_eq!(call_verb("search_files"), Some("Searched"));
        assert_eq!(call_verb("list_directory"), Some("Listed"));
        assert_eq!(call_verb("bash"), Some("Bash"));
        assert_eq!(call_verb("edit_file"), Some("Edited"));
        assert_eq!(call_verb("write_file"), Some("Wrote"));
        assert_eq!(call_verb("unknown_tool"), None);
    }

    #[test]
    fn background_control_tools_parse_and_name_task_id_without_grouping() {
        for (wire, variant) in [
            ("bash_output", KnownTool::BashOutput),
            ("bash_kill", KnownTool::BashKill),
        ] {
            assert_eq!(KnownTool::parse(wire), Some(variant));
            let round_trip: &'static str = variant.into();
            assert_eq!(round_trip, wire);
            assert_eq!(
                call_identity(wire).map(|id| id.keys),
                Some(&["task_id"][..])
            );
            assert_eq!(
                call_target(wire, r#"{"task_id":"bg_0123"}"#).text(),
                "bg_0123"
            );
            assert_eq!(call_target(wire, "{}").text(), "background jobs");
            assert!(!call_target(wire, "{}").is_empty());
            assert!(matches!(call_class(wire), CallClass::Opaque { .. }));
            assert!(group_verb(wire).is_none(), "{wire} must not group");
            assert!(
                call_verb(wire).is_some(),
                "{wire} uses a human verb in transcript rows"
            );
        }
        assert_eq!(
            call_class("bash_output"),
            CallClass::Opaque {
                present: "Checking background task",
                past: "Checked background task",
            }
        );
        assert_eq!(
            call_class("bash_kill"),
            CallClass::Opaque {
                present: "Stopping background task",
                past: "Stopped background task",
            }
        );
        assert_eq!(call_verb("bash_output"), Some("Checked"));
        assert_eq!(call_verb("bash_kill"), Some("Stopped"));
        assert_eq!(running_call_verb("bash_output"), Some("Checking"));
        assert_eq!(running_call_verb("bash_kill"), Some("Stopping"));
        assert_eq!(
            call_target(
                "bash_output",
                r#"{"task_id":"bg_0123456789abcdef0123456789abcdef"}"#
            )
            .text(),
            "bg_01234567",
            "canonical task IDs shorten to 8 hex chars"
        );
    }

    #[test]
    fn background_bash_marks_scope_and_keeps_shell_command() {
        let args = r#"{"command":"cargo run --server","run_in_background":true}"#;
        let target = call_target("bash", args);
        assert_eq!(target.scope, " · background");
        assert_eq!(target.text(), "cargo run --server · background");
        let compact = compact_call_target("bash", args, &subagent::ChildIndex::default());
        assert_eq!(compact.scope, target.scope);
        assert_eq!(compact.activity_text(), "cargo run --server · background");
        let with_output = compact_call_target_with_output(
            "bash",
            args,
            r#"{"task_id":"bg_1","status":"running","mode":"background"}"#,
            &subagent::ChildIndex::default(),
        );
        assert_eq!(with_output, compact);
        assert_eq!(
            shell_command("bash", args).as_deref(),
            Some("cargo run --server")
        );

        for foreground in [
            r#"{"command":"cargo run --server"}"#,
            r#"{"command":"cargo run --server","run_in_background":false}"#,
            r#"{"command":"cargo run --server","run_in_background":"true"}"#,
        ] {
            assert_eq!(call_target("bash", foreground).scope, "");
            assert_eq!(
                compact_call_target("bash", foreground, &subagent::ChildIndex::default()).scope,
                ""
            );
        }
    }

    #[test]
    fn bash_output_view_renders_decoded_lines_short_id_and_no_json_envelope() {
        use pluto_tui::theme::Theme;

        let full_id = "bg_0123456789abcdef0123456789abcdef";
        let args = format!(r#"{{"task_id":"{full_id}"}}"#);
        let out = serde_json::json!({
            "task_id": full_id,
            "status": "exited",
            "exit_code": 0,
            "stdout": "hello\nworld\nline3\nline4\nline5\nline6\n",
            "stderr": "",
            "next_stdout_offset": 999,
            "stdout_oldest_available_offset": 123,
            "owner": "root",
        })
        .to_string();
        let view = tool_view("bash_output", &args, &out);
        assert_eq!(view.headline, "Checked bg_01234567");
        assert_eq!(view.target.text(), "bg_01234567");
        assert_eq!(view.detail.as_deref(), Some("exited · exit 0"));
        assert_eq!(view.budget, Some(MAX_TOOL_BODY_LINES));
        assert_eq!(view.len(), 6);
        assert_eq!(view.shown_lines(), MAX_TOOL_BODY_LINES);
        assert!(view.is_truncated());
        assert!(is_truncated("bash_output", &args, &out));

        let rows: String = view
            .collapsed_rows(80, &Theme::dark())
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rows.contains("hello") && rows.contains("world"), "{rows}");
        for bad in ["task_id", "stdout", "offset", "dropped", "{", full_id] {
            assert!(!rows.contains(bad), "raw envelope leaked `{bad}` in {rows}");
        }

        // Running with empty output renders no body rows and stays non-truncated.
        let running_out = serde_json::json!({
            "task_id": full_id,
            "status": "running",
            "stdout": "",
            "stderr": "",
        })
        .to_string();
        let running = tool_view("bash_output", &args, &running_out);
        assert_eq!(running.detail.as_deref(), Some("running"));
        assert_eq!(running.len(), 0);
        assert!(!running.is_truncated());
        assert!(!is_truncated("bash_output", &args, &running_out));

        // Stderr-only failure still surfaces its message lines.
        let err_out = serde_json::json!({
            "task_id": full_id,
            "status": "exited",
            "exit_code": 2,
            "stdout": "",
            "stderr": "fatal: missing file\n",
        })
        .to_string();
        let err_view = tool_view("bash_output", &args, &err_out);
        assert_eq!(err_view.detail.as_deref(), Some("exited · exit 2"));
        let Body::Opaque(lines) = &err_view.body else {
            panic!("opaque body")
        };
        assert_eq!(lines, &vec!["fatal: missing file".to_string()]);

        // Escape/control sequences in job output never reach rendered spans.
        let esc_out = serde_json::json!({
            "task_id": full_id,
            "status": "exited",
            "exit_code": 0,
            "stdout": "ok \u{1b}[31mred\u{1b}[0m\n",
        })
        .to_string();
        let esc_view = tool_view("bash_output", &args, &esc_out);
        let esc_text = esc_view
            .collapsed_rows(80, &Theme::dark())
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(esc_text.contains("ok red"), "{esc_text}");
        assert!(
            !esc_text.contains("[31m") && !esc_text.contains('\x1b'),
            "{esc_text}"
        );

        // Tool error (non-envelope) still shows its text so failures are never hidden.
        let missing_id = tool_view("bash_output", "{}", "not json at all");
        assert_eq!(missing_id.target.text(), "background jobs");
        assert_eq!(missing_id.detail, None);
        let Body::Opaque(lines) = missing_id.body else {
            panic!("expected opaque body for non-JSON output");
        };
        assert_eq!(lines, vec!["not json at all".to_string()]);
        assert_eq!(missing_id.headline, "Checked background jobs");

        let multi_err = (0..6)
            .map(|i| format!("err line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let multi_view = tool_view("bash_kill", "{}", &multi_err);
        assert_eq!(multi_view.headline, "Stopped background jobs");
        assert!(
            multi_view
                .headline_with_detail()
                .starts_with("Stopped background jobs")
        );
        assert!(!multi_view.headline.contains("bash_kill("));
        assert_eq!(multi_view.len(), 6);
        assert!(multi_view.is_truncated());
        assert!(is_truncated("bash_kill", "{}", &multi_err));
    }

    #[test]
    fn bash_kill_view_renders_no_body_rows_and_killed_summary() {
        use pluto_tui::theme::Theme;

        let full_id = "bg_0123456789abcdef0123456789abcdef";
        let args = format!(r#"{{"task_id":"{full_id}"}}"#);
        let killed_out = r#"{"task_id":"bg_0123456789abcdef0123456789abcdef","status":"killed","already_terminal":false}"#;
        let killed = tool_view("bash_kill", &args, killed_out);
        assert_eq!(killed.headline, "Stopped bg_01234567");
        assert_eq!(killed.detail.as_deref(), Some("killed"));
        assert_eq!(killed.len(), 0);
        assert!(killed.collapsed_rows(80, &Theme::dark()).is_empty());
        assert!(killed.rows(10, 80, &Theme::dark()).is_empty());
        assert!(!killed.is_truncated());
        assert!(!is_truncated("bash_kill", &args, killed_out));

        let signal_out =
            r#"{"task_id":"bg_0123456789abcdef0123456789abcdef","status":"killed","signal":15}"#;
        let sig_view = tool_view("bash_kill", &args, signal_out);
        assert_eq!(sig_view.detail.as_deref(), Some("killed · signal 15"));

        // Tool error (non-JSON) keeps its message body.
        let failed = tool_view("bash_kill", &args, "invalid task_id");
        assert_eq!(failed.len(), 1);
    }

    #[test]
    fn bash_output_list_view_renders_short_lines_and_counts() {
        use pluto_tui::theme::Theme;

        let ids = [
            "bg_aaaa1111aaaa1111aaaa1111aaaa1111",
            "bg_bbbb2222bbbb2222bbbb2222bbbb2222",
            "bg_cccc3333cccc3333cccc3333cccc3333",
            "bg_dddd4444dddd4444dddd4444dddd4444",
            "bg_eeee5555eeee5555eeee5555eeee5555",
        ];
        let tasks: Vec<_> = (0..5)
            .map(|i| {
                let id = ids[i];
                serde_json::json!({
                    "task_id": id,
                    "status": if i % 2 == 0 { "running" } else { "exited" },
                    "command_preview": format!("cargo run -- {i}"),
                })
            })
            .collect();
        let out = serde_json::json!({
            "tasks": tasks,
            "total_count": 5,
            "returned_count": 5,
        })
        .to_string();
        let view = tool_view("bash_output", "{}", &out);
        assert_eq!(view.target.text(), "background jobs");
        assert_eq!(view.detail.as_deref(), Some("5 total · 3 active"));
        assert_eq!(view.len(), 5);
        assert_eq!(view.shown_lines(), MAX_TOOL_BODY_LINES);
        assert!(view.is_truncated());
        assert!(is_truncated("bash_output", "{}", &out));
        let rows = view
            .collapsed_rows(80, &Theme::dark())
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rows.contains("bg_aaaa1111 · running · cargo run -- 0"),
            "{rows}"
        );
        assert!(!rows.contains("command_preview") && !rows.contains('{'));

        let empty_out = r#"{"tasks":[],"total_count":0,"returned_count":0}"#;
        let empty = tool_view("bash_output", "{}", empty_out);
        assert_eq!(empty.detail.as_deref(), Some("0 jobs"));
        assert_eq!(empty.len(), 0);
        assert!(!is_truncated("bash_output", "{}", empty_out));

        // Byte-trimmed list: do not claim the shown subset is the total active count.
        let subset_out = serde_json::json!({
            "tasks": [
                {"task_id": "bg_aaaa1111aaaa1111aaaa1111aaaa1111", "status": "running", "command_preview": "a"},
                {"task_id": "bg_bbbb2222bbbb2222bbbb2222bbbb2222", "status": "exited", "command_preview": "b"},
            ],
            "total_count": 10,
            "returned_count": 2,
        })
        .to_string();
        let subset = tool_view("bash_output", "{}", &subset_out);
        assert_eq!(subset.detail.as_deref(), Some("10 total · 2 shown"));
    }

    #[test]
    fn compact_call_classes_cover_known_and_opaque_tools() {
        assert!(matches!(
            call_class("read_file"),
            CallClass::Explore {
                present: "Reading",
                past: "Read",
                noun: "files"
            }
        ));
        assert!(matches!(
            call_class("edit_file"),
            CallClass::Mutate {
                present: "Editing",
                past: "Edited"
            }
        ));
        assert!(matches!(
            call_class("bash"),
            CallClass::Shell {
                present: "Running",
                past: "Ran",
                completed: "Bash"
            }
        ));
        assert!(matches!(
            call_class("mcp__github__search"),
            CallClass::Opaque {
                present: "Using",
                past: "Used"
            }
        ));
    }

    #[test]
    fn shell_summaries_drop_worktree_preambles_pipelines_and_long_quotes() {
        let command = r#"cd /one && cd '/two' && git commit -m "fix(ui): render a uniformly consistent activity rail" | grep result | head -20"#;
        assert_eq!(shell_summary(command), "git commit -m …");
    }

    #[test]
    fn shell_summaries_flatten_multiline_commands_for_the_activity_rail() {
        let command = "for url in \\\n+  \"https://example.test/one\"; do curl \"$url\"; done";
        let summary = shell_summary(command);
        assert!(
            !summary.contains(['\n', '\r']),
            "summary has a newline: {summary:?}"
        );
        assert!(summary.contains("for url in"));
    }

    #[test]
    fn compact_targets_keep_two_directory_components() {
        let target = compact_call_target(
            "read_file",
            r#"{"absolute_path":"pluto-cli/src/ui/components/status.rs"}"#,
            &subagent::ChildIndex::default(),
        );
        assert_eq!(target.activity_text(), "ui/components/status.rs");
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

    /// A command is the one target with no natural length bound, and a cemented
    /// row is a headline rather than a paragraph.
    #[test]
    fn a_long_command_is_elided_to_the_column_budget() {
        let command = "cargo test -p pluto-cli -- ".to_owned() + &"filter".repeat(40);
        let args = format!(r#"{{"command":"{command}"}}"#);
        let target = call_target("bash", &args);

        assert!(target.is_elided());
        let elided = target.elided();
        assert_eq!(str_width(&elided.text()), MAX_TARGET_COLUMNS);
        assert!(elided.name.ends_with('…'));
        assert!(elided.name.starts_with("cargo test -p pluto-cli -- "));

        // The full command survives in the headline the *expanded* block
        // prints; only the cemented spans are cut.
        let view = tool_view("bash", &args, "done");
        assert!(view.headline.contains(&command));
        assert!(view.is_truncated());
    }

    /// The budget is on the whole target, not on the part that happens to grow:
    /// a long directory may not push the row past the column limit.
    #[test]
    fn a_paths_directory_is_charged_against_the_same_budget() {
        let path = format!("/{}/main.rs", "deep".repeat(40));
        let args = format!(r#"{{"absolute_path":"{path}"}}"#);
        let elided = call_target("read_file", &args).elided();

        assert!(str_width(&elided.text()) <= MAX_TARGET_COLUMNS);
        assert!(elided.directory.ends_with('/'));
    }

    /// A target inside the budget is passed through untouched — no stray `…`,
    /// and no `#n` ordinal on a call that hides nothing.
    #[test]
    fn a_short_target_is_left_whole() {
        let args = r#"{"command":"cargo test"}"#;
        let target = call_target("bash", args);

        assert!(!target.is_elided());
        assert_eq!(target.elided().text(), "cargo test");
        assert!(!is_truncated("bash", args, "one\ntwo"));
    }

    /// Wide characters are charged their real width, or a CJK command would
    /// overrun the row the budget exists to bound.
    #[test]
    fn elision_charges_each_character_its_display_width() {
        let (cut, elided) = elide(&"日".repeat(40), 10);

        assert!(elided);
        assert_eq!(str_width(&cut), 9, "four wide chars plus the ellipsis");
        assert_eq!(cut, "日日日日…");
    }

    // A body line's column limit is read by both the predicate and renderer:
    // pin a fit and a one-column overflow so moving the boundary in both places
    // cannot preserve a false agreement.
    #[test]
    fn a_body_line_is_clipped_exactly_past_its_column_limit() {
        // Mark the tail so the assertions distinguish clipping from the id's
        // own abbreviation marker.
        const END: &str = "END";
        let report = |width: usize| {
            let line = format!("{}{END}", "x".repeat(width - END.len()));
            let output = serde_json::json!({
                "cancelled": [],
                "failed": [["sa_000102030405060708090a0b0c0d0e0f",
                            {"code": "E", "message": line}]]
            })
            .to_string();
            super::tool_view(
                "subagent_cancel",
                r#"{"ids":["sa_000102030405060708090a0b0c0d0e0f"]}"#,
                &output,
                &subagent::ChildIndex::default(),
            )
        };
        let collapsed = |view: &ToolView| {
            view.collapsed_rows(200, &Theme::dark())
                .iter()
                .map(|row| row_text(row))
                .collect::<Vec<_>>()
        };
        // Include the report prefix when sizing the message to the boundary.
        let prefix = str_width("sa_00010203… E: ") as usize;
        let limit = subagent::MAX_REPORT_COLUMNS;

        let fits = report(limit - prefix);
        assert_eq!(fits.len(), 1);
        assert!(!fits.is_truncated(), "a line at the limit hides nothing");
        let rows = collapsed(&fits);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].ends_with(END), "{:?}", rows[0]);

        let over = report(limit - prefix + 1);
        assert!(over.is_truncated(), "one column more must be expandable");
        let rows = collapsed(&over);
        assert_eq!(rows.len(), 1, "a cut line stays one row");
        assert!(!rows[0].contains(END), "{:?}", rows[0]);
        // Expansion wraps the retained line instead of clipping it.
        let full = over.rows(over.len(), 60, &Theme::dark());
        assert!(full.len() > 1, "the whole line wraps past 60 columns");
        assert!(
            full.iter().any(|row| row_text(row).contains(END)),
            "{:?}",
            full.iter().map(|row| row_text(row)).collect::<Vec<_>>()
        );

        // Wide glyphs count as two columns and remain intact at the boundary.
        let wide_body = format!("{}界", "x".repeat(limit - prefix - 2));
        let wide_output = serde_json::json!({
            "cancelled": [],
            "failed": [["sa_000102030405060708090a0b0c0d0e0f",
                        {"code": "E", "message": wide_body}]]
        })
        .to_string();
        let wide_fits = super::tool_view(
            "subagent_cancel",
            r#"{"ids":["sa_000102030405060708090a0b0c0d0e0f"]}"#,
            &wide_output,
            &subagent::ChildIndex::default(),
        );
        assert!(!wide_fits.is_truncated(), "two-column glyph fits exactly");
        assert!(collapsed(&wide_fits)[0].ends_with('界'));

        let wide_over_output = serde_json::json!({
            "cancelled": [],
            "failed": [["sa_000102030405060708090a0b0c0d0e0f",
                        {"code": "E", "message": format!("{}界x", "x".repeat(limit - prefix - 2))}]]
        })
        .to_string();
        let wide_over = super::tool_view(
            "subagent_cancel",
            r#"{"ids":["sa_000102030405060708090a0b0c0d0e0f"]}"#,
            &wide_over_output,
            &subagent::ChildIndex::default(),
        );
        assert!(wide_over.is_truncated());
        let shown = collapsed(&wide_over);
        assert_eq!(shown.len(), 1);
        assert!(shown[0].ends_with('…'), "{shown:?}");
        assert!(
            wide_over
                .rows(wide_over.len(), 60, &Theme::dark())
                .iter()
                .any(|row| row_text(row).ends_with("界x"))
        );

        let ordinary_text = format!("{}ORDINARY_TAIL", "ordinary body content ".repeat(6));
        let ordinary = super::tool_view(
            "bash",
            "{}",
            &ordinary_text,
            &subagent::ChildIndex::default(),
        );
        assert!(
            !ordinary.is_truncated(),
            "ordinary tool bodies keep their own policy"
        );
        let ordinary_rows = ordinary.collapsed_rows(200, &Theme::dark());
        assert!(
            ordinary_rows
                .iter()
                .any(|row| row_text(row).contains("ORDINARY_TAIL"))
        );
    }

    // The cheap predicate and laid-out view must agree so expand ordinals
    // number only rows the renderer actually truncates.
    #[test]
    fn agrees_with_tool_view() {
        let long_diff: String = (0..17).map(|i| format!("+l{i}\n")).collect();
        let long_command = format!(r#"{{"command":"{}"}}"#, "e".repeat(200));
        let cases = [
            ("bash", "{}", "one\ntwo".to_string()),
            ("bash", "{}", (0..9).map(|i| format!("l{i}\n")).collect()),
            // A headline elision is the second route to truncation, and the
            // one the body length cannot see: two lines of output, still
            // expandable.
            ("bash", long_command.as_str(), "one\ntwo".to_string()),
            ("edit_file", "{}", report("@@ -1 +1 @@\n+x", false)),
            ("edit_file", "{}", report(long_diff.trim_end(), false)),
            ("edit_file", "{}", "not a report".to_string()),
            // A mutation renders whole and is never expandable, however long
            // its diff; the cheap predicate has to agree.
            ("write_file", "{}", created("@@ -1,0 +1,1 @@\n+only")),
            ("write_file", "{}", created("")),
            // A listing counts its rows, not the length of the object
            // that carries them.
            ("list_directory", "{}", listing(&["a", "b"])),
            ("list_directory", "{}", listing(&["a", "b", "c", "d"])),
            // Three rows sit exactly at the budget; an envelope counted as
            // text would push this over it.
            ("list_directory", "{}", listing(&["a", "b", "c"])),
            ("list_directory", "{}", "not a listing at all".to_string()),
            // A subagent row's body is its awaited summary, which neither the
            // args width nor the output line count can see. A four-line
            // summary over a one-line output is the shape that disagreed.
            (
                "delegate",
                r#"{"agent":"reviewer","prompt":"p"}"#,
                subagent_result_output(4),
            ),
            (
                "delegate",
                r#"{"agent":"reviewer","prompt":"p"}"#,
                subagent_result_output(2),
            ),
            // No outcome: the body falls back to the output, so the ordinary
            // line count applies again.
            (
                "delegate",
                r#"{"agent":"reviewer","prompt":"p"}"#,
                r#"{"id":"sa_0","ordinal":1,"outcome":null}"#.to_string(),
            ),
            ("subagent_status", "{}", "not a status envelope".to_string()),
            (
                "subagent_cancel",
                r#"{"ids":["sa_000102030405060708090a0b0c0d0e0f"]}"#,
                r#"{"cancelled":[],"failed":[]}"#.to_string(),
            ),
            (
                "bash_output",
                r#"{"task_id":"bg_0123456789abcdef0123456789abcdef"}"#,
                r#"{"task_id":"bg_0123456789abcdef0123456789abcdef","status":"exited","exit_code":0,"stdout":"a
b
c
d
e
f
","stderr":""}"#.to_string(),
            ),
            (
                "bash_output",
                r#"{"task_id":"bg_0123456789abcdef0123456789abcdef"}"#,
                r#"{"task_id":"bg_0123456789abcdef0123456789abcdef","status":"exited","exit_code":0,"stdout":"a
b
","stderr":""}"#.to_string(),
            ),
            (
                "bash_kill",
                r#"{"task_id":"bg_0123456789abcdef0123456789abcdef"}"#,
                r#"{"task_id":"bg_0123456789abcdef0123456789abcdef","status":"killed"}"#.to_string(),
            ),
            ("bash_output", "{}", "error text".to_string()),
        ];
        for (name, args, output) in cases {
            assert_eq!(
                is_truncated(name, args, &output),
                tool_view(name, args, &output).is_truncated(),
                "{name} / {args} / {output}"
            );
        }
    }

    /// A create renders its whole body: not seeing what was written was the
    /// defect. It still drops the hunk headers, and still reports no removals.
    #[test]
    fn a_create_shows_its_whole_body_and_drops_the_empty_removal_count() {
        let diff = (0..60)
            .map(|i| format!("+line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let view = tool_view(
            "write_file",
            "{}",
            &created(&format!("@@ -1,0 +1,60 @@\n{diff}")),
        );
        // No ` -0`: a create removed nothing, and a count that can never read
        // otherwise is a column spent saying so.
        assert_eq!(view.headline, "Wrote src/palindrome.rs +60");
        assert_eq!(view.budget, None);
        assert!(
            !view.is_truncated(),
            "a mutation renders whole and has nothing to expand"
        );
        // 60, not 61: the hunk header is dropped, so the count agrees with the
        // `+60` in the headline.
        assert_eq!(view.len(), 60);
        // Every row renders at the count the transcript draws to.
        assert_eq!(view.shown_lines(), 60);
        let expanded = body(&view, 60);
        assert_eq!(expanded.len(), 60);
        assert!(
            !expanded.iter().any(|row| row.contains("@@")),
            "a create has no 'before' for a hunk header to point into: {expanded:?}"
        );
        // Numbering still runs off the header that was dropped, so the file
        // reads from line 1.
        assert!(
            expanded[0].trim_start().starts_with("1 +line0"),
            "{expanded:?}"
        );
        assert!(
            expanded[59].trim_start().starts_with("60 +line59"),
            "{expanded:?}"
        );
    }

    /// An overwrite is a real diff against real previous content, so it keeps
    /// its hunk header and its removal count.
    #[test]
    fn a_non_create_mutation_keeps_its_body() {
        let view = tool_view(
            "write_file",
            "{}",
            &report("@@ -1,2 +1,2 @@\n-a\n+b", false),
        );
        assert_eq!(view.headline, "Wrote src/main.rs +2 -1");
        assert_eq!(view.budget, None);
        assert_eq!(body(&view, 60).len(), 3);
    }

    /// The engine's `--- summary ---` is the two fs tools talking to
    /// themselves. Rendering it verbatim spent the whole three-line budget on a
    /// wire marker and pushed the count that answered the call past the fold.
    #[test]
    fn a_listings_counts_become_a_headline_detail_and_its_rows_the_body() {
        let view = tool_view("list_directory", "{}", &listing(&["src", "tests"]));
        assert_eq!(view.detail.as_deref(), Some("2 entries"));
        assert_eq!(body(&view, 40), vec!["  src", "  tests"]);
        // `list_directory` with no path named is the workspace root, `.`.
        assert_eq!(view.headline_with_detail(), "list_directory(.) — 2 entries");

        // A search says what it found and where. `files_matched` is what
        // distinguishes the two shapes, so it also picks the noun.
        let search = serde_json::json!({
            "matches": ["src/a.rs:1:fn main", "src/b.rs:7:fn main"],
            "files_matched": 2, "files_searched": 9, "truncated": false
        })
        .to_string();
        let view = tool_view("search_files", "{}", &search);
        assert_eq!(view.detail.as_deref(), Some("2 matches in 2 files"));
        assert_eq!(
            body(&view, 40),
            vec!["  src/a.rs:1:fn main", "  src/b.rs:7:fn main"]
        );

        // Singulars read as singulars, and a truncated result says so.
        assert_eq!(
            tool_view("list_directory", "{}", &listing(&["only"]))
                .detail
                .as_deref(),
            Some("1 entry")
        );
        let truncated = serde_json::json!({
            "entries": ["a"], "directories": 0, "files": 1, "truncated": true
        })
        .to_string();
        assert_eq!(
            tool_view("list_directory", "{}", &truncated)
                .detail
                .as_deref(),
            Some("1 entry (truncated)")
        );
        // An empty listing is a real answer, and says so rather than going
        // silent — this is the case a bare row list could not express.
        assert_eq!(
            tool_view("list_directory", "{}", &listing(&[]))
                .detail
                .as_deref(),
            Some("0 entries")
        );
    }

    /// A result that is not a listing must not eat the body or invent a detail
    /// — a failed call returns a bare error string through this same path.
    #[test]
    fn a_non_listing_result_falls_through_to_the_opaque_form() {
        for output in [
            "list_directory failed: permission denied",
            "not json at all",
            r#"{"unrelated": 1}"#,
        ] {
            let view = tool_view("list_directory", "{}", output);
            assert_eq!(view.detail, None, "{output}");
            assert!(!body(&view, 40).is_empty(), "{output}");
        }
        // A tool that returns no listing is untouched, even when its output
        // happens to be JSON carrying one of the field names.
        let view = tool_view("bash", "{}", r#"{"entries":["a","b"]}"#);
        assert_eq!(view.detail, None);
        assert_eq!(body(&view, 40).len(), 1);
    }

    /// The gutter is sized over the whole diff, not over the rows a given
    /// render happens to draw, so a partial render starts its text in the same
    /// column as the full one. Sizing it off the visible rows would shift every
    /// line sideways as soon as more of the body was drawn.
    #[test]
    fn the_gutter_width_is_fixed_for_the_whole_diff() {
        // Numbers cross a digit boundary inside the tail.
        let rows: Vec<String> = (0..24).map(|i| format!("+row{i}")).collect();
        let diff = format!("@@ -95,0 +95,{} @@\n{}", rows.len(), rows.join("\n"));
        let view = tool_view("edit_file", "{}", &report(&diff, false));

        let theme = Theme::dark();
        let partial = view.rows(16, 40, &theme);
        let expanded = view.rows(view.len(), 40, &theme);
        // Same source rows render identically whether or not the tail is drawn.
        assert_eq!(partial.len(), 16, "partial render must stop where asked");
        for (at, row) in partial.iter().enumerate() {
            assert_eq!(
                row_text(row),
                row_text(&expanded[at]),
                "row {at} moved when the rest of the body was drawn"
            );
        }
        // The three-digit numbers in the tail set the gutter width for the
        // two-digit ones above them, so the text column never drifts.
        let gutters: Vec<u16> = expanded
            .iter()
            .map(|row| str_width(row[0].text()))
            .collect();
        assert!(
            gutters.windows(2).all(|pair| pair[0] == pair[1]),
            "gutter column drifted: {gutters:?}"
        );
        let rendered: Vec<String> = expanded.iter().map(|row| row_text(row)).collect();
        assert!(
            rendered.iter().any(|row| row.contains("100")),
            "{rendered:?}"
        );
    }

    /// One column, however wide the frame. A deletion is numbered where it
    /// *was*, everything else where it *is*, and the row's own sign says which —
    /// so a second column carrying the other side would restate the sign at a
    /// cost of roughly ten columns on every row.
    #[test]
    fn a_wide_diff_still_numbers_one_side() {
        // Two deletions against one insertion, so the sides diverge below.
        let rendered = diff_body("@@ -10,4 +10,3 @@\n a\n-b\n-c\n+B\n d", 120);
        assert_eq!(
            rendered,
            vec![
                "     @@ -10,4 +10,3 @@",
                "  10  a",
                "  11 -b",
                "  12 -c",
                "  11 +B",
                "  12  d",
            ]
        );
    }

    /// The number is worth a column only while there is still room to read the
    /// code beside it, so it drops out at a narrow width rather than wrapping
    /// every line to keep it.
    #[test]
    fn the_gutter_degrades_to_none_when_the_text_would_be_a_sliver() {
        let rows = diff_rows("@@ -10,2 +10,2 @@\n a\n-b\n+B");
        let mode = |width: u16| gutter_for(&rows, width);
        assert!(
            matches!(mode(120), Gutter::Single { .. }),
            "{:?}",
            mode(120)
        );
        assert!(matches!(mode(30), Gutter::Single { .. }), "{:?}", mode(30));
        assert_eq!(mode(6), Gutter::None);

        // The boundary itself, both sides of it. Two-digit numbers make the
        // gutter three columns wide, so `MIN_GUTTERED_TEXT_COLUMNS` of text
        // needs exactly 11 — and 11 must keep the gutter, not drop it.
        let columns = match mode(120) {
            Gutter::Single { columns } => u16::try_from(columns).unwrap(),
            other => panic!("expected a single gutter: {other:?}"),
        };
        let boundary = columns + 1 + MIN_GUTTERED_TEXT_COLUMNS;
        assert!(
            matches!(mode(boundary), Gutter::Single { .. }),
            "the minimum text width must still be gutterable: {:?}",
            mode(boundary)
        );
        assert_eq!(
            mode(boundary - 1),
            Gutter::None,
            "one column short of the minimum must drop the gutter"
        );

        // A diff with no usable hunk header has no numbers to show at all.
        let unnumbered = diff_rows("+one\n+two");
        assert_eq!(gutter_for(&unnumbered, 200), Gutter::None);
    }

    /// Wide characters occupy two columns each. A gutter measured in bytes
    /// would let a CJK diff line overflow the frame, which the transcript's
    /// width invariants forbid.
    #[test]
    fn wide_characters_stay_inside_the_frame() {
        let diff = "@@ -1,3 +1,3 @@\n \u{8ffd}\u{52a0}\u{3055}\u{308c}\u{305f}\u{884c}\u{3092}\u{78ba}\u{8a8d}\u{3059}\u{308b}\n-\u{524a}\u{9664}\u{3055}\u{308c}\u{305f}\u{884c}\u{3067}\u{3059}\u{304c}\u{3053}\u{308c}\u{306f}\u{3068}\u{3066}\u{3082}\u{9577}\u{3044}\u{884c}\u{3067}\u{3059}\n+\u{7f6e}\u{63db}\u{5f8c}\u{306e}\u{884c}";
        let view = tool_view("edit_file", "{}", &report(diff, false));
        for width in [12u16, 20, 40, 80] {
            // The transcript hands a body the frame width less its two-column
            // indent, which `rows` then re-adds — so a row lands at exactly
            // `width`, never past it.
            for row in body(&view, width.saturating_sub(2)) {
                assert!(
                    str_width(&row) <= width,
                    "row {row:?} ({} cols) exceeds width {width}",
                    str_width(&row)
                );
            }
        }
    }

    /// A `write_file` mutation report whose `operation` field is absent (an
    /// older transcript, a hand-built result) must not be mistaken for a
    /// create and silently lose its body.
    #[test]
    fn a_report_without_an_operation_is_not_a_create() {
        let output = serde_json::json!({
            "path": "src/main.rs",
            "lines_added": 2,
            "lines_removed": 1,
            "diff": "@@ -1,1 +1,2 @@\n-a\n+b",
        })
        .to_string();
        let view = tool_view("write_file", "{}", &output);
        assert_eq!(view.budget, None);
        assert_eq!(view.headline, "Wrote src/main.rs +2 -1");
        assert!(!body(&view, 40).is_empty());
    }

    /// A `create` mutation report, as `write_file` writes one.
    fn created(diff: &str) -> String {
        serde_json::json!({
            "operation": "create",
            "path": "src/palindrome.rs",
            "final_size": 10,
            "sha256": "0".repeat(64),
            "lines_added": 60,
            "lines_removed": 0,
            "diff": diff,
            "diff_truncated": false,
        })
        .to_string()
    }

    /// A `list_directory` result, as the engine's `Listing` serializes one.
    /// An `update_plan` report as the engine serializes it.
    fn plan(items: &[(&str, &str)]) -> String {
        serde_json::json!({
            "items": items
                .iter()
                .map(|(content, status)| serde_json::json!({
                    "content": content, "status": status
                }))
                .collect::<Vec<_>>(),
            "done": items.iter().filter(|(_, status)| *status == "done").count(),
            "total": items.len(),
        })
        .to_string()
    }

    #[test]
    fn a_plan_renders_as_a_checklist_whose_glyph_names_each_status() {
        let view = tool_view(
            "update_plan",
            r#"{"items":[]}"#,
            &plan(&[
                ("wire the ledger", "done"),
                ("render the block", "in_progress"),
                ("run the gates", "pending"),
            ]),
        );

        assert_eq!(view.detail.as_deref(), Some("1 of 3 done"));
        assert_eq!(
            body(&view, 40),
            vec![
                "  ● wire the ledger",
                "  ◐ render the block",
                "  ○ run the gates",
            ]
        );

        let theme = Theme::dark();
        let rows = view.collapsed_rows(40, &theme);
        let style_for = |needle: &str| {
            rows.iter()
                .flat_map(|row| row.iter())
                .find_map(|span| match span {
                    Span::Styled { text, style } if text.contains(needle) => Some(*style),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no styled span containing {needle:?}"))
        };
        assert_eq!(style_for("●").foreground, Some(theme.tool_result));
        assert_eq!(style_for("◐").foreground, Some(theme.reasoning));
        assert_eq!(style_for("○").foreground, Some(theme.muted));
        let completed = style_for("wire the ledger");
        assert_eq!(completed.foreground, Some(theme.muted));
        assert!(completed.attributes.strikethrough);
    }

    /// The headline count comes from the engine's `done`, not from a second
    /// count taken here — the model and the reader must be told the same
    /// number, and `in_progress` is not `done` in either of them.
    #[test]
    fn the_plan_detail_reports_the_engines_done_count() {
        let view = tool_view("update_plan", "{}", &plan(&[("only", "in_progress")]));
        assert_eq!(view.detail.as_deref(), Some("0 of 1 done"));

        let empty = tool_view("update_plan", "{}", &plan(&[]));
        assert_eq!(empty.detail.as_deref(), Some("0 of 0 done"));
        assert!(body(&empty, 40).is_empty());
    }

    /// A failed call returns a bare error string through the same path, and
    /// must not be rendered as an empty checklist with a `0 of 0 done` detail.
    #[test]
    fn a_non_plan_result_falls_through_to_the_opaque_form() {
        for output in ["update_plan failed: a plan holds at most 64 items", "{}"] {
            let view = tool_view("update_plan", "{}", output);
            assert_eq!(view.detail, None, "{output}");
            assert_eq!(body(&view, 60), vec![format!("  {output}")], "{output}");
        }
    }

    /// A plan longer than the body budget is expandable, counted by items
    /// rather than by the lines of the JSON it arrived in — the whole report is
    /// one line, so a line count would answer "never truncated".
    #[test]
    fn a_plan_past_the_body_budget_counts_its_items() {
        let long: Vec<_> = (0..MAX_TASK_BODY_LINES + 1)
            .map(|_| ("step", "pending"))
            .collect();
        assert!(is_truncated("update_plan", "{}", &plan(&long)));

        let short: Vec<_> = (0..MAX_TASK_BODY_LINES)
            .map(|_| ("step", "pending"))
            .collect();
        assert!(!is_truncated("update_plan", "{}", &plan(&short)));
    }

    /// An awaited `delegate` result whose summary is `lines` long.
    fn subagent_result_output(lines: usize) -> String {
        let summary = (0..lines)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        serde_json::json!({
            "id": "sa_000102030405060708090a0b0c0d0e0f",
            "ordinal": 2,
            "outcome": {
                "status": "completed",
                "summary": summary,
                "changed_files": {
                    "tracked": [], "shared": [],
                    "untracked_writes_possible": false, "truncated": false
                },
                "verification": [],
                "unresolved": [],
                "truncation": {"summary": false, "verification": false, "unresolved": false}
            }
        })
        .to_string()
    }

    fn listing(entries: &[&str]) -> String {
        serde_json::json!({
            "entries": entries,
            "directories": 0,
            "files": entries.len(),
            "truncated": false,
        })
        .to_string()
    }
}
