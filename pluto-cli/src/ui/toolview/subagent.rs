//! How a subagent call reads: the target beside its verb, the detail that
//! qualifies it, and the body beneath it.
//!
//! Separate from the rest of `toolview` for two reasons. These five tools are
//! the only ones whose identity is split across *both* payloads — `delegate`
//! takes its agent and title from the arguments and its ordinal from the
//! result — so one `call_identity` key cannot name them. And they are the ones
//! carrying free text that must never reach a row: `delegate`'s `prompt` and
//! `subagent_send`'s `text` are both unbounded, and the opaque fallback's
//! `whole(args)` put the whole of the first into the transcript.
//!
//! Every payload here is parsed defensively. A failed call's output is an
//! error string rather than the JSON below, and a row whose output does not
//! parse keeps its arguments-only target and renders the output as its body —
//! the error text is the one thing the reader needs in that case.
//!
//! They are also the only tools whose rows need something *neither* payload
//! carries. `subagent_send` and `subagent_cancel` are handed bare ids, and a
//! collected outcome is reported by id — so the ordinal and the agent come
//! from child records through a [`ChildIndex`], which [`named_children`] asks
//! for by id and the caller freezes onto the row before it cements.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::{CallTarget, KnownTool};

/// Display columns a delegate row's title keeps.
///
/// The engine bounds `title` at `MAX_TITLE_BYTES` (120), which is already more
/// than a headline should spend on a label that sits *after* the two fields
/// that identify the child. Cut here rather than leaning on
/// [`super::MAX_TARGET_COLUMNS`], which would elide the ordinal and the agent
/// first — they are at the front of the string.
const MAX_TITLE_COLUMNS: usize = 48;

/// Hex characters of a `SubagentId` kept when no ordinal is available.
///
/// An id is `sa_` plus 32 hex characters. Eight is 32 bits of the 128, which
/// distinguishes the at most `MAX_CONCURRENT_CHILDREN` children of one root
/// beyond any practical doubt while staying scannable.
const ID_HEX_SHOWN: usize = 8;

/// Fixed collapsed-row limit: body budgets count source lines, while a few
/// long summaries can still dominate the screen. The awaited row is exempt;
/// `ctrl+o` must retain the full report text.
pub(super) const MAX_REPORT_COLUMNS: usize = 110;

/// What a subagent row needs about one child and no payload carries.
///
/// `subagent_send` and `subagent_cancel` are handed ids and nothing else, and
/// `subagent_result` reports per id — so the ordinal and agent the reader
/// scans for are not in either payload. They come from the UI's child records,
/// which outlive the process in the history database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChildFacts {
    pub(crate) ordinal: u16,
    pub(crate) agent: String,
}

impl ChildFacts {
    /// `#2 reviewer`, or the ordinal alone for a child with no agent name.
    fn label(&self) -> String {
        match self.agent.trim() {
            "" => format!("#{}", self.ordinal),
            agent => format!("#{} {agent}", self.ordinal),
        }
    }
}

/// The children one row names, resolved from child records and then frozen.
///
/// Frozen rather than looked up per frame because a cemented row has already
/// reached the terminal's own scrollback, which cannot be revised: a `cost`
/// that arrived one frame later would change the row's width after the fact.
/// A child whose facts were not available when its row cemented keeps the
/// shortened-id fallback permanently, which is wrong but stable — and the
/// alternative is a row that rewrites itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ChildIndex(BTreeMap<String, ChildFacts>);

impl ChildIndex {
    /// Record what is known about a child, replacing any earlier entry.
    ///
    /// Replacing is safe because only `cost` can change: a child's ordinal and
    /// agent are assigned once at spawn and never reassigned, so a second note
    /// can only be the same identity with its spend now final.
    pub(crate) fn note(&mut self, id: impl Into<String>, facts: ChildFacts) {
        self.0.insert(id.into(), facts);
    }

    fn get(&self, id: &str) -> Option<&ChildFacts> {
        self.0.get(id)
    }

    /// Just the children `ids` names, for freezing onto one cemented row.
    pub(crate) fn subset<'a>(&self, ids: impl IntoIterator<Item = &'a str>) -> Self {
        Self(
            ids.into_iter()
                .filter_map(|id| Some((id.to_owned(), self.get(id)?.clone())))
                .collect(),
        )
    }
}

/// The children a subagent call names, so a caller can resolve exactly those.
///
/// Derived from the payloads rather than listed per tool at the call site: the
/// parser that reads an id for display is the one that knows where that id
/// lives, so a tool cannot be joined in one place and missed in the other.
pub(crate) fn named_children(tool: KnownTool, args: &str, output: &str) -> Vec<String> {
    let mut ids = Vec::new();
    match tool {
        KnownTool::Delegate => {
            ids.extend(
                serde_json::from_str::<DelegateOutput>(output)
                    .ok()
                    .and_then(|output| output.id),
            );
        }
        KnownTool::SubagentSend => {
            ids.extend(
                serde_json::from_str::<SendArgs>(args)
                    .ok()
                    .and_then(|args| args.id),
            );
        }
        KnownTool::SubagentCancel => {
            ids.extend(
                serde_json::from_str::<CancelArgs>(args)
                    .map(|args| args.ids)
                    .unwrap_or_default(),
            );
            // The result's ids are a subset of `ids` today. Read anyway, so
            // this reports what the *payloads* name rather than encoding an
            // assumption about which of the two is authoritative.
            if let Ok(parsed) = serde_json::from_str::<CancelOutput>(output) {
                ids.extend(entry_ids(&parsed.cancelled));
                ids.extend(entry_ids(&parsed.failed));
            }
        }
        KnownTool::SubagentResult => {
            if let Ok(parsed) = serde_json::from_str::<ResultOutput>(output) {
                ids.extend(entry_ids(&parsed.finished));
                ids.extend(entry_ids(&parsed.failed));
                ids.extend(
                    parsed
                        .pending
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_owned),
                );
            }
        }
        // A status page's own entries carry their ordinal, agent and title, so
        // those rows need no join. The children it could not snapshot do: they
        // are preserved by id alone, exactly as a cancellation's are.
        KnownTool::SubagentStatus => {
            if let Ok(parsed) = serde_json::from_str::<StatusOutput>(output) {
                ids.extend(entry_ids(&parsed.failed));
            }
        }
        // The remaining tools name no child at all.
        KnownTool::ReadFile
        | KnownTool::SearchFiles
        | KnownTool::ListDirectory
        | KnownTool::EditFile
        | KnownTool::WriteFile
        | KnownTool::Bash
        | KnownTool::BashOutput
        | KnownTool::BashKill
        | KnownTool::UpdatePlan
        | KnownTool::Diff => {}
    }
    ids
}

/// Successful spawn acknowledgements and fully collected reports are summarized
/// by child lifecycle rows. Keep partial, failed, timed-out, and unknown rows.
pub(crate) fn is_successful_subagent_receipt(
    name: &str,
    args: &str,
    output: &str,
    children: &ChildIndex,
) -> bool {
    match KnownTool::parse(name) {
        Some(KnownTool::Delegate) => {
            let Ok(output) = serde_json::from_str::<DelegateOutput>(output) else {
                return false;
            };
            output.outcome.is_none()
                && output.id.as_deref().is_some_and(|id| {
                    pluto_engine::identity::SubagentId::try_from(id.to_owned()).is_ok()
                })
                && output.ordinal.is_some()
                && serde_json::from_str::<DelegateArgs>(args).is_ok()
        }
        Some(KnownTool::SubagentResult) => {
            let Ok(output) = serde_json::from_str::<ResultOutput>(output) else {
                return false;
            };
            !output.finished.is_empty()
                && output.pending.is_empty()
                && output.failed.is_empty()
                && output.failed_rows.is_empty()
                && !output.timed_out
                && output.next_cursor.is_none()
                && output
                    .finished
                    .iter()
                    .all(|entry| finished_result_is_known(entry, children))
        }
        _ => false,
    }
}

fn finished_result_is_known(entry: &serde_json::Value, children: &ChildIndex) -> bool {
    let Some(id) = entry.get(0).and_then(serde_json::Value::as_str) else {
        return false;
    };
    if children.get(id).is_none() {
        return false;
    }
    entry
        .get(1)
        .cloned()
        .and_then(|value| serde_json::from_value::<Outcome>(value).ok())
        .is_some_and(|outcome| outcome.status.is_some())
}

/// The leading id of each `[id, …]` entry.
fn entry_ids(entries: &[serde_json::Value]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|entry| entry.get(0)?.as_str().map(str::to_owned))
        .collect()
}

/// How one subagent call reads, over and above its verb.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SubagentRow {
    /// The target beside the verb: `#2 reviewer · "title"`.
    pub(crate) target: CallTarget,
    /// What the call amounted to: `completed · 3 files`, `1 pending`.
    pub(crate) detail: Option<String>,
    /// The body this row renders, or `None` when the payload was not one of
    /// the envelopes below and the caller should fall back to the raw output.
    ///
    /// `Some(vec![])` and `None` are different answers, and the distinction is
    /// the whole point: a `spawn` result *was* understood and has nothing to
    /// show, so rendering its `{"id":…,"ordinal":2,"outcome":null}` under the
    /// row would be JSON in the transcript again. A failed call's error string
    /// is `None`, and that text is the one thing worth reading.
    pub(crate) body: Option<Vec<String>>,
    /// Fixed limit for collapsed report bodies; `None` leaves single-child
    /// summaries and unrecognized raw output intact.
    pub(crate) line_columns: Option<usize>,
}

impl SubagentRow {
    /// A row whose body is a report: one line per child, cut by column in the
    /// collapsed form only.
    fn report(target: CallTarget, detail: Option<String>, body: Vec<String>) -> Self {
        Self {
            target,
            detail,
            body: Some(body),
            line_columns: Some(MAX_REPORT_COLUMNS),
        }
    }
}

/// Describe a subagent call from its two payloads.
///
/// `output` is empty while the call is in flight, which is why nothing here
/// requires it: a running `delegate` names its agent and title from the
/// arguments and gains its ordinal when the result arrives.
pub(crate) fn row(tool: KnownTool, args: &str, output: &str, children: &ChildIndex) -> SubagentRow {
    match tool {
        KnownTool::Delegate => delegate_row(args, output, children),
        KnownTool::SubagentSend => send_row(args, output, children),
        KnownTool::SubagentCancel => cancel_row(args, output, children),
        KnownTool::SubagentStatus => status_row(output, children),
        KnownTool::SubagentResult => result_row(output, children),
        // `row` is reached only through `KnownTool::is_subagent`. Listed rather
        // than caught by `_` so a tool moved into that set has to be described
        // here instead of silently rendering as an empty row.
        KnownTool::ReadFile
        | KnownTool::SearchFiles
        | KnownTool::ListDirectory
        | KnownTool::EditFile
        | KnownTool::WriteFile
        | KnownTool::Bash
        | KnownTool::BashOutput
        | KnownTool::BashKill
        | KnownTool::UpdatePlan
        | KnownTool::Diff => SubagentRow::default(),
    }
}

#[derive(Debug, Deserialize)]
struct DelegateArgs {
    agent: Option<String>,
    title: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DelegateOutput {
    id: Option<String>,
    ordinal: Option<i64>,
    outcome: Option<Outcome>,
    #[serde(default)]
    reported_input_tokens: Option<serde_json::Value>,
    #[serde(default)]
    reported_output_tokens: Option<serde_json::Value>,
    #[serde(default)]
    elapsed_ms: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct Outcome {
    status: Option<pluto_engine::tools::TerminalStatus>,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    changed_files: ChangedFiles,
}

#[derive(Debug, Default, Deserialize)]
struct ChangedFiles {
    #[serde(default)]
    tracked: Vec<String>,
    #[serde(default)]
    shared: Vec<String>,
}

/// `Delegated #2 reviewer · "supervisor review" — completed · 3 files`, over
/// the child's summary.
///
/// The summary renders inline rather than only behind `ctrl+o`: an awaited
/// delegation's outcome is the most useful thing on the row, and it pays the
/// same three-line budget as every other tool body, with the rest one `ctrl+o`
/// away. A `spawn` or `detached` call carries no outcome and gets no detail —
/// the row must not imply a result that has not happened.
///
/// `children` is unused: a `delegate` call names its own agent and title in
/// its arguments and gains its ordinal from its result. Taken anyway so every
/// arm of [`row`] has one shape, and so a reader does not have to check
/// whether this one is the exception.
fn delegate_row(args: &str, output: &str, _children: &ChildIndex) -> SubagentRow {
    let args: DelegateArgs = serde_json::from_str(args).unwrap_or(DelegateArgs {
        agent: None,
        title: None,
    });
    let parsed: Option<DelegateOutput> = serde_json::from_str(output).ok();
    let ordinal = parsed.as_ref().and_then(|output| output.ordinal);
    let completion = parsed.as_ref().and_then(completion_detail);
    let agent = args.agent.unwrap_or_default();
    let title = args
        .title
        .map(|title| super::clip_columns(&title, MAX_TITLE_COLUMNS))
        .filter(|title| !title.trim().is_empty());
    let target = CallTarget {
        directory: ordinal.map_or_else(String::new, |ordinal| format!("#{ordinal} ")),
        name: agent,
        scope: title.map_or_else(String::new, |title| format!(" · \"{title}\"")),
    };
    let (detail, body) = match parsed {
        // Understood, and awaited: the child's summary is the body.
        Some(DelegateOutput {
            outcome: Some(outcome),
            ..
        }) => {
            let mut detail = outcome_detail(&outcome);
            if let Some(completion) = completion.as_deref() {
                detail.push_str(" · ");
                detail.push_str(completion);
            }
            (
                Some(detail),
                Some(
                    outcome
                        .summary
                        .lines()
                        .map(str::to_owned)
                        .filter(|line| !line.trim().is_empty())
                        .collect(),
                ),
            )
        }
        // Understood, and not awaited: no outcome exists yet, and the row must
        // not imply one. Nothing to render under it either.
        Some(_) => (None, Some(Vec::new())),
        // Either still in flight, or a failure whose output is an error
        // string. The caller renders what it has.
        None => (None, None),
    };
    SubagentRow {
        target,
        detail,
        body,
        // The exemption named in `MAX_REPORT_COLUMNS`: this body is one
        // child's summary, rendered as the lines the child wrote.
        line_columns: None,
    }
}

// Incomplete or invalid optional metadata leaves the outcome readable.
// Saturating addition prevents corrupt counts from wrapping low.
fn completion_detail(output: &DelegateOutput) -> Option<String> {
    let input = output.reported_input_tokens.as_ref()?.as_u64()?;
    let output_tokens = output.reported_output_tokens.as_ref()?.as_u64()?;
    let elapsed_ms = output.elapsed_ms.as_ref()?.as_u64()?;
    let total = input.saturating_add(output_tokens);
    let elapsed = crate::ui::contract::format_elapsed(std::time::Duration::from_millis(elapsed_ms));
    Some(format!("{total} tokens · {elapsed}"))
}

/// `completed · 3 files`, or the terminal status alone when nothing changed.
fn outcome_detail(outcome: &Outcome) -> String {
    let status = outcome.status.map_or("finished", terminal_status_label);
    let changed = outcome.changed_files.tracked.len() + outcome.changed_files.shared.len();
    if changed == 0 {
        return status.to_owned();
    }
    format!("{status} · {}", super::plural(changed, "file", "files"))
}

/// The one-word form of a terminal status.
///
/// Matched exhaustively on the engine's own enum rather than taking its
/// `Display`, which renders `budget_exhausted` with the underscore it is
/// serialized with. A new terminal status is a compile error here.
fn terminal_status_label(status: pluto_engine::tools::TerminalStatus) -> &'static str {
    use pluto_engine::tools::TerminalStatus;
    match status {
        TerminalStatus::Completed => "completed",
        TerminalStatus::Cancelled => "cancelled",
        TerminalStatus::Killed => "killed",
        TerminalStatus::Failed => "failed",
        TerminalStatus::BudgetExhausted => "budget exhausted",
    }
}

#[derive(Debug, Deserialize)]
struct SendArgs {
    id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SendOutput {
    #[allow(dead_code, reason = "parsed only to recognize the envelope")]
    route: String,
}

/// `Sent to #2 reviewer`.
///
/// `text` is never read. It is a steering message, unbounded, and the same
/// hazard `prompt` was. The result carries only `route`, whose sole variant is
/// `steered` — a rejection comes back as a tool error — so it earns no detail;
/// the row's `✓` already says the message landed.
fn send_row(args: &str, output: &str, children: &ChildIndex) -> SubagentRow {
    let id = serde_json::from_str::<SendArgs>(args)
        .ok()
        .and_then(|args| args.id)
        .unwrap_or_default();
    SubagentRow {
        target: child_target(&id, children),
        detail: None,
        body: understood::<SendOutput>(output),
        // Nothing to show, so nothing to cut.
        line_columns: None,
    }
}

/// `Some(vec![])` when `output` is the envelope `T` describes, `None` when it
/// is something else — an error string, or nothing yet.
///
/// For a tool whose result genuinely holds nothing to show: `subagent_send`
/// carries only a `route` whose one variant is `steered`. A tool that reports
/// on children builds real body lines instead, because an empty body is not
/// expandable and `ctrl+o` would reach nothing.
fn understood<T: serde::de::DeserializeOwned>(output: &str) -> Option<Vec<String>> {
    serde_json::from_str::<T>(output).ok().map(|_| Vec::new())
}

/// One child's failure, as every subagent tool serializes it.
#[derive(Debug, Default, Deserialize)]
struct Failure {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

impl Failure {
    /// `NotFound: no such child`, or whichever half is present.
    fn text(&self) -> String {
        match (self.code.trim(), self.message.trim()) {
            ("", "") => "failed".to_owned(),
            ("", message) => message.to_owned(),
            (code, "") => code.to_owned(),
            (code, message) => format!("{code}: {message}"),
        }
    }
}

/// A row the engine could not expose by id, named by its ordinal instead.
#[derive(Debug, Deserialize)]
struct FailedRow {
    ordinal: Option<i64>,
    failure: Option<Failure>,
}

impl FailedRow {
    /// `#5 InvalidRow: stored id was not canonical`.
    fn line(&self) -> String {
        let slot = self
            .ordinal
            .map_or_else(|| "#?".to_owned(), |ordinal| format!("#{ordinal}"));
        let failure = self
            .failure
            .as_ref()
            .map_or_else(|| "unreadable".to_owned(), |failure| failure.text());
        report_line(&format!("{slot} {failure}"))
    }
}

/// `[id, failure]`, as `failure_entry` writes it, read tolerantly.
///
/// Tolerantly because a line is worth degrading on its own: a shape this CLI
/// models wrongly must cost that one line, not the counts beside it and not
/// the rest of the report.
fn failure_line(entry: &serde_json::Value, children: &ChildIndex) -> String {
    let id = entry.get(0).and_then(serde_json::Value::as_str);
    let failure = entry
        .get(1)
        .cloned()
        .and_then(|value| serde_json::from_value::<Failure>(value).ok())
        .unwrap_or_default();
    report_line(&format!(
        "{} {}",
        id.map_or_else(|| "?".to_owned(), |id| child_label(id, children)),
        failure.text()
    ))
}

/// Flatten embedded newlines so each child stays on one source row. The full
/// line remains available to expansion; clipping belongs to the collapsed view.
fn report_line(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

#[derive(Debug, Deserialize)]
struct CancelArgs {
    #[serde(default)]
    ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CancelOutput {
    #[serde(default)]
    cancelled: Vec<serde_json::Value>,
    #[serde(default)]
    failed: Vec<serde_json::Value>,
}

/// `Cancelled #1 reviewer, #2 tester — 1 of 2 failed`, over one line per id.
///
/// The body carries each failure's text. Counting them in the detail and
/// dropping the reason left a partial cancellation saying only that something
/// failed, with the one field that said *what* nowhere on the row or behind
/// `ctrl+o`.
fn cancel_row(args: &str, output: &str, children: &ChildIndex) -> SubagentRow {
    let ids = serde_json::from_str::<CancelArgs>(args)
        .map(|args| args.ids)
        .unwrap_or_default();
    let named = ids
        .iter()
        .map(|id| child_label(id, children))
        .collect::<Vec<_>>()
        .join(", ");
    let parsed = serde_json::from_str::<CancelOutput>(output).ok();
    // Only the failures are worth a word: the cancelled count is the length of
    // the list already rendered beside the verb.
    let detail = parsed.as_ref().and_then(|output| {
        (!output.failed.is_empty()).then(|| {
            format!(
                "{} of {} failed",
                output.failed.len(),
                output.failed.len() + output.cancelled.len()
            )
        })
    });
    let body = parsed.map(|output| {
        let mut body: Vec<String> = output
            .cancelled
            .iter()
            .map(|entry| {
                let id = entry
                    .get(0)
                    .and_then(serde_json::Value::as_str)
                    .map_or_else(|| "?".to_owned(), |id| child_label(id, children));
                // `cancelled`, `killed` or `already_finished` — the three are
                // materially different and the row shows only one count.
                let outcome = entry
                    .get(1)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("cancelled")
                    .replace('_', " ");
                report_line(&format!("{id} {outcome}"))
            })
            .collect();
        body.extend(
            output
                .failed
                .iter()
                .map(|entry| failure_line(entry, children)),
        );
        body
    });
    let target = CallTarget {
        directory: String::new(),
        name: named,
        scope: String::new(),
    };
    // `body` is `None` for a result this row did not recognize, where the
    // caller renders the raw output and there is no report to cut.
    match body {
        Some(body) => SubagentRow::report(target, detail, body),
        None => SubagentRow {
            target,
            detail,
            body: None,
            line_columns: None,
        },
    }
}

#[derive(Debug, Deserialize)]
struct StatusOutput {
    #[serde(default)]
    subagents: Vec<StatusEntry>,
    #[serde(default)]
    failed: Vec<serde_json::Value>,
    #[serde(default)]
    failed_rows: Vec<FailedRow>,
}

#[derive(Debug, Deserialize)]
struct StatusEntry {
    ordinal: Option<i64>,
    /// `Option`, not `#[serde(default)]`: `default` covers an *absent* field
    /// and not an explicit `null`, and a single null in one entry would
    /// otherwise fail the whole envelope and discard the row — counts and all.
    agent: Option<String>,
    title: Option<String>,
    status: Option<StatusState>,
}

impl StatusEntry {
    /// `#1 reviewer · "supervisor review" working`.
    ///
    /// Unlike every other row here, a status entry carries its own ordinal,
    /// agent and title — so this needs no join, and the plan's claim that it
    /// did was wrong.
    fn line(&self, state: &str) -> String {
        let slot = self
            .ordinal
            .map_or_else(|| "#?".to_owned(), |ordinal| format!("#{ordinal}"));
        let agent = self.agent.as_deref().unwrap_or_default();
        let title = self.title.as_deref().unwrap_or_default().trim();
        let named = match (agent.trim(), title) {
            ("", "") => slot,
            ("", title) => format!("{slot} \"{title}\""),
            (agent, "") => format!("{slot} {agent}"),
            (agent, title) => format!("{slot} {agent} · \"{title}\""),
        };
        report_line(&format!("{named} {state}"))
    }
}

#[derive(Debug, Deserialize)]
struct StatusState {
    #[serde(default)]
    state: String,
    #[serde(default)]
    detail: serde_json::Value,
}

/// `Checked 3 subagents — 2 working, 1 completed`, over one line per child.
///
/// The tally is built from the states present rather than from a fixed list,
/// so a state this CLI has never seen still appears under its own wire name
/// instead of being counted as something else or dropped. The body names each
/// child and carries each unreadable row's reason, which the tally can only
/// count.
fn status_row(output: &str, children: &ChildIndex) -> SubagentRow {
    let Ok(parsed) = serde_json::from_str::<StatusOutput>(output) else {
        return SubagentRow::default();
    };
    let count = parsed.subagents.len();
    let unreadable = parsed.failed.len() + parsed.failed_rows.len();
    let mut tally: Vec<(String, usize)> = Vec::new();
    let mut body: Vec<String> = Vec::with_capacity(count + unreadable);
    for entry in &parsed.subagents {
        let label = entry.status.as_ref().map_or_else(
            || "unknown".to_owned(),
            |status| match status.detail.as_str() {
                // A finished child's `detail` is its terminal status, which is
                // the part worth counting: three `finished` rows hide that one
                // of them failed.
                Some(detail) if status.state == "finished" => detail.replace('_', " "),
                _ => status.state.replace('_', " "),
            },
        );
        body.push(entry.line(&label));
        match tally.iter_mut().find(|(seen, _)| *seen == label) {
            Some((_, seen)) => *seen += 1,
            None => tally.push((label, 1)),
        }
    }
    body.extend(
        parsed
            .failed
            .iter()
            .map(|entry| failure_line(entry, children)),
    );
    body.extend(parsed.failed_rows.iter().map(FailedRow::line));
    let mut detail = tally
        .into_iter()
        .map(|(label, count)| format!("{count} {label}"))
        .collect::<Vec<_>>();
    if unreadable > 0 {
        detail.push(format!("{unreadable} unreadable"));
    }
    SubagentRow::report(
        CallTarget {
            directory: String::new(),
            name: super::plural(count, "subagent", "subagents"),
            scope: String::new(),
        },
        (!detail.is_empty()).then(|| detail.join(", ")),
        body,
    )
}

#[derive(Debug, Deserialize)]
struct ResultOutput {
    #[serde(default)]
    finished: Vec<serde_json::Value>,
    #[serde(default)]
    pending: Vec<serde_json::Value>,
    #[serde(default)]
    failed: Vec<serde_json::Value>,
    /// Page rows whose stored id was not canonical enough to expose, present
    /// only for an operation-scoped page. They are outcomes the call *asked*
    /// for and did not get, so leaving them out of the total made a page of
    /// nothing but unreadable rows read `Collected 0 of 0 outcomes`.
    #[serde(default)]
    failed_rows: Vec<FailedRow>,
    #[serde(default)]
    timed_out: bool,
    #[serde(default)]
    next_cursor: Option<String>,
}

/// `Collected 2 of 5 outcomes — 1 pending, 1 failed, 1 unreadable, timed out`,
/// over one line per child.
///
/// The body is a report rather than the raw payload: up to 32 outcomes at
/// 16 KiB each is not something to show three lines of. It is also not empty,
/// which is what the first version of this row got wrong — an empty body is
/// not expandable, so `ctrl+o` reached nothing at all and a failure's message
/// was discarded rather than merely collapsed.
fn result_row(output: &str, children: &ChildIndex) -> SubagentRow {
    let Ok(parsed) = serde_json::from_str::<ResultOutput>(output) else {
        return SubagentRow::default();
    };
    let finished = parsed.finished.len();
    let total = finished + parsed.pending.len() + parsed.failed.len() + parsed.failed_rows.len();
    let mut detail = Vec::new();
    if !parsed.pending.is_empty() {
        detail.push(format!("{} pending", parsed.pending.len()));
    }
    if !parsed.failed.is_empty() {
        detail.push(format!("{} failed", parsed.failed.len()));
    }
    if !parsed.failed_rows.is_empty() {
        detail.push(format!("{} unreadable", parsed.failed_rows.len()));
    }
    if parsed.timed_out {
        detail.push("timed out".to_owned());
    }
    // Finished first, then what is still owed, then what cannot be had: the
    // reader is looking for results, and the order a page returned its ids in
    // is not information they have.
    let mut body: Vec<String> = parsed
        .finished
        .iter()
        .map(|entry| outcome_line(entry, children))
        .collect();
    body.extend(parsed.pending.iter().map(|id| {
        let id = id
            .as_str()
            .map_or_else(|| "?".to_owned(), |id| child_label(id, children));
        report_line(&format!("{id} pending"))
    }));
    body.extend(
        parsed
            .failed
            .iter()
            .map(|entry| failure_line(entry, children)),
    );
    body.extend(parsed.failed_rows.iter().map(FailedRow::line));
    SubagentRow::report(
        CallTarget {
            directory: String::new(),
            name: format!(
                "{finished} of {}",
                super::plural(total, "outcome", "outcomes")
            ),
            scope: String::new(),
        },
        (!detail.is_empty()).then(|| detail.join(", ")),
        body,
    )
}

// One child per source row: flatten line breaks but preserve the full summary
// for the expanded view.
fn outcome_line(entry: &serde_json::Value, children: &ChildIndex) -> String {
    let id = entry
        .get(0)
        .and_then(serde_json::Value::as_str)
        .map_or_else(|| "?".to_owned(), |id| child_label(id, children));
    let outcome = entry
        .get(1)
        .cloned()
        .and_then(|value| serde_json::from_value::<Outcome>(value).ok());
    let Some(outcome) = outcome else {
        return report_line(&format!("{id} finished"));
    };
    let summary = outcome.summary.trim();
    let detail = outcome_detail(&outcome);
    if summary.is_empty() {
        report_line(&format!("{id} {detail}"))
    } else {
        report_line(&format!("{id} {detail} — {summary}"))
    }
}

/// How a row names a child: `#2 reviewer`, split so the ordinal recedes and
/// the agent is the lit half — the same split a `delegate` row uses.
///
/// The fallback is the shortened id, deliberately, rather than `#?`: a blank
/// or a question mark names nothing the user could look up, and this row has
/// to stay identifiable for a child whose records this process never loaded.
fn child_target(id: &str, children: &ChildIndex) -> CallTarget {
    let Some(facts) = children.get(id) else {
        return CallTarget {
            directory: String::new(),
            name: short_id(id),
            scope: String::new(),
        };
    };
    CallTarget {
        directory: format!("#{} ", facts.ordinal),
        name: facts.agent.clone(),
        scope: String::new(),
    }
}

/// [`child_target`] as one string, for the places that name several children
/// on a line and so cannot ink one of them differently from the next.
fn child_label(id: &str, children: &ChildIndex) -> String {
    children
        .get(id)
        .map_or_else(|| short_id(id), ChildFacts::label)
}

/// `sa_1a2b3c4d` — the prefix plus [`ID_HEX_SHOWN`] characters.
///
/// A value that is not a `SubagentId` at all is truncated the same way rather
/// than echoed: `args` is a provider string, and an unbounded one has no place
/// in a headline.
fn short_id(id: &str) -> String {
    super::clip_columns(id, "sa_".len() + ID_HEX_SHOWN)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "sa_000102030405060708090a0b0c0d0e0f";
    const SECOND: &str = "sa_0f0e0d0c0b0a09080706050403020100";

    /// [`row`] with no child records, which is the fallback every row takes
    /// when a child's facts are unavailable. The joined form is asserted
    /// separately, against an index built by [`index`].
    fn row(tool: KnownTool, args: &str, output: &str) -> SubagentRow {
        super::row(tool, args, output, &ChildIndex::default())
    }

    fn facts(ordinal: u16, agent: &str) -> ChildFacts {
        ChildFacts {
            ordinal,
            agent: agent.to_owned(),
        }
    }

    fn index(entries: &[(&str, ChildFacts)]) -> ChildIndex {
        let mut index = ChildIndex::default();
        for (id, facts) in entries {
            index.note(*id, facts.clone());
        }
        index
    }

    fn delegate_output(ordinal: i64, outcome: serde_json::Value) -> String {
        serde_json::json!({
            "id": "sa_000102030405060708090a0b0c0d0e0f",
            "ordinal": ordinal,
            "outcome": outcome
        })
        .to_string()
    }

    fn outcome(status: &str, summary: &str, tracked: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "status": status,
            "summary": summary,
            "changed_files": {
                "tracked": tracked,
                "shared": [],
                "untracked_writes_possible": false,
                "truncated": false
            },
            "verification": [],
            "unresolved": [],
            "truncation": {"summary": false, "verification": false, "unresolved": false}
        })
    }

    /// The prompt is the field that made these rows unreadable, so its absence
    /// is asserted against the whole rendered target rather than against the
    /// parse — a later identity key added by mistake would still show up here.
    #[test]
    fn a_delegate_row_names_the_child_and_never_its_prompt() {
        let args = serde_json::json!({
            "agent": "reviewer",
            "prompt": "Review the finalization retry cap and confirm the two-phase enum \
                       releases its slot. Report anything that does not restore state.",
            "mode": "spawn",
            "title": "supervisor review"
        })
        .to_string();
        let row = row(
            KnownTool::Delegate,
            &args,
            &delegate_output(2, serde_json::Value::Null),
        );

        assert_eq!(row.target.text(), "#2 reviewer · \"supervisor review\"");
        assert!(!row.target.text().contains("Review the finalization"));
        assert!(!row.target.text().contains("retry cap"));
        // A `spawn` call has no outcome, and the row must not imply one. Its
        // result *was* understood, so the body is empty rather than absent —
        // the envelope it parsed must not render as the row's body.
        assert_eq!(row.detail, None);
        assert_eq!(row.body, Some(Vec::new()));
    }

    /// With no title, the agent is what identifies the call — never the prompt.
    #[test]
    fn a_delegate_row_falls_back_to_the_agent_when_no_title_was_given() {
        let args = serde_json::json!({"agent": "reviewer", "prompt": "secret brief"}).to_string();
        let row = row(KnownTool::Delegate, &args, "");

        assert_eq!(row.target.text(), "reviewer");
        assert!(!row.target.text().contains("secret brief"));
    }

    #[test]
    fn an_awaited_delegate_row_carries_its_status_change_count_and_summary() {
        let args = serde_json::json!({"agent": "reviewer", "prompt": "p"}).to_string();
        let output = delegate_output(
            2,
            outcome(
                "completed",
                "retry cap is correct\ntwo tests do not restore state",
                &["a.rs", "b.rs"],
            ),
        );
        let row = row(KnownTool::Delegate, &args, &output);

        assert_eq!(row.detail.as_deref(), Some("completed · 2 files"));
        assert_eq!(
            row.body,
            Some(vec![
                "retry cap is correct".to_owned(),
                "two tests do not restore state".to_owned()
            ])
        );
    }

    /// An outcome that changed nothing says so by omission rather than by
    /// `0 files`, and a non-success status is still named.
    #[test]
    fn an_outcome_without_changes_shows_its_status_alone() {
        let args = serde_json::json!({"agent": "reviewer", "prompt": "p"}).to_string();
        let output = delegate_output(1, outcome("budget_exhausted", "ran out", &[]));
        let row = row(KnownTool::Delegate, &args, &output);

        assert_eq!(row.detail.as_deref(), Some("budget exhausted"));
    }

    /// A failed `delegate` returns its error string, not the JSON above. The
    /// row keeps what it can name from the arguments and leaves the body to
    /// the caller, which renders the error — the one thing worth reading.
    #[test]
    fn a_failed_call_keeps_its_arguments_target_and_yields_its_error_text() {
        let args =
            serde_json::json!({"agent": "reviewer", "prompt": "p", "title": "t"}).to_string();
        let row = row(
            KnownTool::Delegate,
            &args,
            "DetachedUnavailable: detached delegation is not available",
        );

        assert_eq!(row.target.text(), "reviewer · \"t\"");
        assert_eq!(row.detail, None);
        // `None`, not an empty body: the caller must fall back to the raw
        // output, because that is where the error message is.
        assert_eq!(row.body, None);
    }

    /// `subagent_send` and `subagent_cancel` are handed ids and nothing else.
    /// The id is shortened rather than blanked, and `text` never appears.
    #[test]
    fn id_only_rows_shorten_the_id_and_drop_the_message() {
        let send = row(
            KnownTool::SubagentSend,
            &serde_json::json!({
                "id": "sa_000102030405060708090a0b0c0d0e0f",
                "text": "stop editing the parser"
            })
            .to_string(),
            r#"{"route":"steered"}"#,
        );
        assert_eq!(send.target.text(), "sa_00010203…");
        assert!(!send.target.text().contains("stop editing"));

        let cancel = row(
            KnownTool::SubagentCancel,
            &serde_json::json!({
                "ids": [
                    "sa_000102030405060708090a0b0c0d0e0f",
                    "sa_0f0e0d0c0b0a09080706050403020100"
                ]
            })
            .to_string(),
            &serde_json::json!({
                "cancelled": [["sa_000102030405060708090a0b0c0d0e0f", "cancelled"]],
                "failed": [["sa_0f0e0d0c0b0a09080706050403020100", {"code": "NotFound", "message": "gone"}]]
            })
            .to_string(),
        );
        assert_eq!(cancel.target.text(), "sa_00010203…, sa_0f0e0d0c…");
        assert_eq!(cancel.detail.as_deref(), Some("1 of 2 failed"));
    }

    /// A finished child is tallied by its terminal status, not by `finished`:
    /// three finished rows that hide one failure are the case this guards.
    #[test]
    fn a_status_row_tallies_terminal_statuses_and_counts_unreadable_rows() {
        let output = serde_json::json!({
            "subagents": [
                {"id": "sa_a", "ordinal": 1, "agent": "reviewer", "title": null,
                 "mode": "spawn", "status": {"state": "working"}},
                {"id": "sa_b", "ordinal": 2, "agent": "reviewer", "title": null,
                 "mode": "spawn", "status": {"state": "finished", "detail": "completed"}},
                {"id": "sa_c", "ordinal": 3, "agent": "reviewer", "title": null,
                 "mode": "spawn", "status": {"state": "finished", "detail": "failed"}},
                {"id": "sa_d", "ordinal": 4, "agent": "reviewer", "title": null,
                 "mode": "spawn", "status": {"state": "waiting_approval"}}
            ],
            "failed": [],
            "failed_rows": [{"ordinal": 5, "failure": {"code": "InvalidRow", "message": "bad"}}],
            "next_cursor": null
        })
        .to_string();
        let row = row(KnownTool::SubagentStatus, "{}", &output);

        assert_eq!(row.target.text(), "4 subagents");
        assert_eq!(
            row.detail.as_deref(),
            Some("1 working, 1 completed, 1 failed, 1 waiting approval, 1 unreadable")
        );
        // A status entry carries its own ordinal, agent and title, so this row
        // needs no child-metadata join — and the unreadable slot's reason is
        // here rather than only counted.
        assert_eq!(
            row.body,
            Some(vec![
                "#1 reviewer working".to_owned(),
                "#2 reviewer completed".to_owned(),
                "#3 reviewer failed".to_owned(),
                "#4 reviewer waiting approval".to_owned(),
                "#5 InvalidRow: bad".to_owned(),
            ])
        );
    }

    #[test]
    fn a_result_row_counts_outcomes_pending_failures_and_a_timeout() {
        let output = serde_json::json!({
            "finished": [["sa_a", outcome("completed", "done", &[])]],
            "pending": ["sa_b", "sa_c"],
            "failed": [["sa_d", {"code": "Gone", "message": "m"}]],
            "timed_out": true
        })
        .to_string();
        let row = row(KnownTool::SubagentResult, r#"{"mode":"ready"}"#, &output);

        assert_eq!(row.target.text(), "1 of 4 outcomes");
        assert_eq!(
            row.detail.as_deref(),
            Some("2 pending, 1 failed, timed out")
        );
        // One line per child, and every reason present: the collapsed row can
        // only count these, and an empty body is not expandable.
        assert_eq!(
            row.body,
            Some(vec![
                "sa_a completed — done".to_owned(),
                "sa_b pending".to_owned(),
                "sa_c pending".to_owned(),
                "sa_d Gone: m".to_owned(),
            ])
        );
    }

    #[test]
    fn only_fully_collected_known_child_receipts_can_be_hidden() {
        let children = index(&[(FIRST, facts(1, "reviewer"))]);
        let complete = serde_json::json!({
            "finished": [[FIRST, outcome("completed", "done", &[])]],
            "pending": [],
            "failed": [],
            "timed_out": false
        })
        .to_string();
        assert!(is_successful_subagent_receipt(
            "subagent_result",
            r#"{"mode":"all"}"#,
            &complete,
            &children
        ));

        for output in [
            serde_json::json!({
                "finished": [[FIRST, {"summary": "missing terminal status"}]],
                "pending": [], "failed": [], "timed_out": false
            }),
            serde_json::json!({
                "finished": [[FIRST, outcome("completed", "done", &[])]],
                "pending": [], "failed": [], "timed_out": false,
                "next_cursor": "sr1_next_page"
            }),
            serde_json::json!({
                "finished": [[SECOND, outcome("completed", "done", &[])]],
                "pending": [], "failed": [], "timed_out": false
            }),
        ] {
            assert!(
                !is_successful_subagent_receipt(
                    "subagent_result",
                    r#"{"mode":"all"}"#,
                    &output.to_string(),
                    &children
                ),
                "receipt was hidden without a complete known outcome: {output}"
            );
        }

        assert!(is_successful_subagent_receipt(
            "delegate",
            r#"{"continue_from":"sa_000102030405060708090a0b0c0d0e0f","prompt":"follow up"}"#,
            &delegate_output(1, serde_json::Value::Null),
            &ChildIndex::default()
        ));
        assert!(!is_successful_subagent_receipt(
            "delegate",
            r#"{"agent":"reviewer","prompt":"review"}"#,
            r#"{"id":"invalid","ordinal":1,"outcome":null}"#,
            &ChildIndex::default()
        ));
    }

    /// An operation page's unreadable rows are outcomes the call asked for and
    /// did not get. Omitting them made a page of nothing else read
    /// `Collected 0 of 0 outcomes` — a call that asked for nothing.
    #[test]
    fn a_result_row_counts_unreadable_page_rows_and_names_their_reason() {
        let output = serde_json::json!({
            "finished": [],
            "pending": [],
            "failed": [],
            "failed_rows": [
                {"ordinal": 5, "failure": {"code": "InvalidRow", "message": "not canonical"}}
            ],
            "timed_out": false
        })
        .to_string();
        let row = row(KnownTool::SubagentResult, r#"{"mode":"all"}"#, &output);

        assert_eq!(row.target.text(), "0 of 1 outcome");
        assert_eq!(row.detail.as_deref(), Some("1 unreadable"));
        assert_eq!(
            row.body,
            Some(vec!["#5 InvalidRow: not canonical".to_owned()])
        );
    }

    /// A partial cancellation keeps the reason. `already_finished` is also not
    /// `cancelled`, and the row shows only one count for both.
    #[test]
    fn a_cancel_row_names_each_outcome_and_keeps_the_failure_reason() {
        let row = row(
            KnownTool::SubagentCancel,
            r#"{"ids":["sa_a","sa_b"]}"#,
            &serde_json::json!({
                "cancelled": [["sa_a", "already_finished"]],
                "failed": [["sa_b", {"code": "CleanupIncomplete", "message": "still running"}]]
            })
            .to_string(),
        );

        assert_eq!(row.detail.as_deref(), Some("1 of 2 failed"));
        assert_eq!(
            row.body,
            Some(vec![
                "sa_a already finished".to_owned(),
                "sa_b CleanupIncomplete: still running".to_owned(),
            ])
        );
    }

    /// An explicit `null` where a string was modelled must cost at most the
    /// field. `#[serde(default)]` covers an absent field and not a null one, so
    /// a `"title": null` failed the whole envelope and discarded the row —
    /// counts, tally and every reason with it.
    #[test]
    fn a_null_field_costs_its_own_line_and_not_the_whole_row() {
        let output = serde_json::json!({
            "subagents": [
                {"id": "sa_a", "ordinal": 1, "agent": null, "title": null,
                 "mode": "spawn", "status": {"state": "working"}}
            ],
            "failed": [],
            "failed_rows": [],
            "next_cursor": null
        })
        .to_string();
        let row = row(KnownTool::SubagentStatus, "{}", &output);

        assert_eq!(row.target.text(), "1 subagent");
        assert_eq!(row.detail.as_deref(), Some("1 working"));
        assert_eq!(row.body, Some(vec!["#1 working".to_owned()]));
    }

    /// A title is cut by display columns, so a wide-character title cannot
    /// spend twice the row it was budgeted. Newlines flatten for the same
    /// reason: a headline is one row.
    #[test]
    fn a_long_title_is_cut_by_display_columns_and_flattened() {
        let title = "辛".repeat(40);
        let args = serde_json::json!({"agent": "a", "prompt": "p", "title": title}).to_string();
        let scope = row(KnownTool::Delegate, &args, "").target.scope;
        // Two columns per character, so the cut lands well inside 40 of them.
        assert!(scope.contains('…'), "{scope}");
        assert!(
            pluto_tui::geometry::str_width(&scope) as usize <= MAX_TITLE_COLUMNS + " · \"\"".len(),
            "{scope}"
        );

        let args =
            serde_json::json!({"agent": "a", "prompt": "p", "title": "two\nlines"}).to_string();
        assert_eq!(
            row(KnownTool::Delegate, &args, "").target.scope,
            " · \"two lines\""
        );
    }

    /// The join's whole point: an id names nothing the reader can act on, and
    /// `#2 reviewer` is the handle they already have from the `delegate` row
    /// and the state band.
    ///
    /// Split the way a `delegate` target is — ordinal in `directory`, agent in
    /// `name` — so the renderer mutes and lights the same halves on both rows.
    #[test]
    fn a_joined_send_row_names_its_child_by_ordinal_and_agent() {
        let args = serde_json::json!({"id": FIRST, "text": "stop editing the parser"}).to_string();
        let joined = super::row(
            KnownTool::SubagentSend,
            &args,
            r#"{"route":"steered"}"#,
            &index(&[(FIRST, facts(2, "reviewer"))]),
        );

        assert_eq!(joined.target.directory, "#2 ");
        assert_eq!(joined.target.name, "reviewer");
        assert_eq!(joined.target.text(), "#2 reviewer");
        assert!(!joined.target.text().contains("stop editing"));
    }

    /// A mixed call keeps the fallback live beside the join: a child this
    /// process never loaded records for must still be identifiable, which is
    /// why the fallback is a shortened id and not `#?`.
    #[test]
    fn a_cancel_row_joins_what_it_can_and_shortens_the_rest() {
        let args = serde_json::json!({"ids": [FIRST, SECOND]}).to_string();
        let output = serde_json::json!({
            "cancelled": [[FIRST, "cancelled"]],
            "failed": [[SECOND, {"code": "NotFound", "message": "gone"}]]
        })
        .to_string();
        let joined = super::row(
            KnownTool::SubagentCancel,
            &args,
            &output,
            &index(&[(FIRST, facts(1, "reviewer"))]),
        );

        assert_eq!(joined.target.text(), "#1 reviewer, sa_0f0e0d0c…");
        assert_eq!(
            joined.body,
            Some(vec![
                "#1 reviewer cancelled".to_owned(),
                "sa_0f0e0d0c… NotFound: gone".to_owned(),
            ])
        );
    }

    /// A collected report is keyed by id in every one of its three lists, so
    /// all three join — a report that named one list by ordinal and the others
    /// by id would read as if they described different children.
    #[test]
    fn a_collected_report_names_every_list_by_ordinal_and_agent() {
        let output = serde_json::json!({
            "finished": [[FIRST, outcome("completed", "done", &[])]],
            "pending": [SECOND],
            "failed": [["sa_0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a",
                        {"code": "HostGone", "message": "shut down"}]],
            "timed_out": false
        })
        .to_string();
        let joined = super::row(
            KnownTool::SubagentResult,
            r#"{"mode":"all"}"#,
            &output,
            &index(&[
                (FIRST, facts(1, "reviewer")),
                (SECOND, facts(2, "tester")),
                ("sa_0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a", facts(3, "")),
            ]),
        );

        assert_eq!(
            joined.body,
            Some(vec![
                "#1 reviewer completed — done".to_owned(),
                "#2 tester pending".to_owned(),
                // No agent name: the ordinal alone, never a bare `#`.
                "#3 HostGone: shut down".to_owned(),
            ])
        );
    }

    /// What the producer must resolve, per tool. `named_children` is the one
    /// definition of it, so a tool whose row joins an id it did not report
    /// here would render the fallback forever with nothing failing.
    #[test]
    fn named_children_reports_every_id_either_payload_carries() {
        let ids = |tool, args: &str, output: &str| named_children(tool, args, output);

        assert_eq!(
            ids(
                KnownTool::Delegate,
                r#"{"agent":"a","prompt":"p"}"#,
                &delegate_output(2, serde_json::Value::Null)
            ),
            vec![FIRST.to_owned()]
        );
        assert_eq!(
            ids(
                KnownTool::SubagentSend,
                &serde_json::json!({"id": FIRST, "text": "t"}).to_string(),
                r#"{"route":"steered"}"#
            ),
            vec![FIRST.to_owned()]
        );
        // Both payloads, deduplicated by the index rather than here: a
        // cancellation's result repeats ids its arguments already named.
        assert_eq!(
            ids(
                KnownTool::SubagentCancel,
                &serde_json::json!({"ids": [FIRST]}).to_string(),
                &serde_json::json!({"cancelled": [], "failed": [[SECOND, {}]]}).to_string()
            ),
            vec![FIRST.to_owned(), SECOND.to_owned()]
        );
        assert_eq!(
            ids(
                KnownTool::SubagentResult,
                "{}",
                &serde_json::json!({
                    "finished": [[FIRST, serde_json::Value::Null]],
                    "pending": [SECOND],
                    "failed": []
                })
                .to_string()
            ),
            vec![FIRST.to_owned(), SECOND.to_owned()]
        );
        // A status page's entries carry their own identity; only the children
        // it could not snapshot are preserved by id alone.
        assert_eq!(
            ids(
                KnownTool::SubagentStatus,
                "{}",
                &serde_json::json!({
                    "subagents": [{"id": FIRST, "ordinal": 1, "agent": "a", "title": "t",
                                   "mode": "spawn", "status": {"state": "working"}}],
                    "failed": [[SECOND, {"code": "Gone", "message": "m"}]]
                })
                .to_string()
            ),
            vec![SECOND.to_owned()]
        );
        assert!(ids(KnownTool::Bash, r#"{"command":"ls"}"#, "out").is_empty());
    }

    /// The frozen subset is what a cemented row keeps, and it must hold every
    /// child that row names and nothing else — a row carrying the whole
    /// session's children would grow with the session.
    #[test]
    fn a_frozen_subset_keeps_only_the_children_its_row_names() {
        let all = index(&[(FIRST, facts(1, "reviewer")), (SECOND, facts(2, "tester"))]);
        let subset = all.subset([FIRST, "sa_unknown"]);

        assert_eq!(subset.get(FIRST), Some(&facts(1, "reviewer")));
        assert_eq!(subset.get(SECOND), None);
        assert_eq!(subset.get("sa_unknown"), None);
    }
}
