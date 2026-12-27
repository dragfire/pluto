//! Content and policy-independent vocabulary owned by the transcript.
//!
//! These types are shared by transcript transitions and the renderer, but do
//! not know about the screen coordinator. Keeping them here prevents the
//! state owner from becoming a dependency of its own content model.

use std::time::Duration;

use crate::ui::contract::TICK_INTERVAL;
use crate::ui::toolview::subagent::ChildIndex;
use crate::ui::toolview::{self, is_truncated};
use pluto_engine::agent::{BudgetKind, BudgetUsage, ToolStatus};
use pluto_engine::history::MessageId;
use pluto_engine::identity::SubagentId;
use pluto_engine::providers::ToolCallId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveContent {
    Empty,
    Spinner {
        label: String,
        detail: Option<SpinnerDetail>,
    },
    /// The root answer is visible while the operation waits for owned child
    /// outcomes before another model request can start. Volatile like a
    /// spinner: this lifecycle state must never become transcript history.
    WaitingChildren,
    /// A provider has named a file-mutation tool but has not yet completed its
    /// arguments, so it cannot be approved or executed. Volatile only: this
    /// must never become transcript history.
    ToolCallPreparation(PreparingCall),
    Markdown(String),
    Reasoning(ReasoningState),
    /// A compact record of reasoning that was collapsed when the window
    /// closed. Keeping it cemented avoids rendering the same thought both as
    /// a full live window and as a receipt.
    ///
    /// It carries the thought because it is the thought's one durable home:
    /// the row shows only a duration, so `ctrl+o` is the only way back to the
    /// text, and every such row must answer that key. Holding it here rather
    /// than in the neighbouring `ActivityReceipt` also keeps the home
    /// unconditional — a segment whose reasoning arrived before its first call
    /// has no receipt to hide the text in, which is how it used to be lost.
    ThoughtReceipt {
        elapsed: Duration,
        thought: String,
    },
    /// Volatile compact activity. The complete call chronology remains in the
    /// value so a receipt can be expanded without consulting the engine.
    Activity(ActivityState),
    /// A settled compact activity receipt. It is append-only like every other
    /// cemented transcript item; expansion adds a new companion item.
    ActivityReceipt(ActivityState),
    ActivityExpanded(ActivityState),
    ToolComplete {
        name: String,
        args: String,
        output: String,
        status: ToolStatus,
    },
    /// A user-requested full re-render of a previously truncated tool's output
    /// (see `Screen::expand_latest` / `Screen::expand_tool`). Always
    /// cemented as a NEW item — the truncated `ToolComplete` original is never
    /// mutated. Its body renders in both layouts (explicit override of zen's
    /// summary-only rule). No `status`: the `↳` header is neutral; the
    /// original summary line already carries ✓/✗.
    ToolExpanded {
        name: String,
        args: String,
        output: String,
    },
    /// A user-requested full re-render of a reasoning block that the scrolling
    /// window clipped (see `Screen::expand_latest`). Cemented as a NEW item
    /// beneath the window, showing the thought from its beginning. Like
    /// `ToolExpanded` it renders in both layouts — an explicit request beats
    /// zen's "no reasoning" rule.
    ReasoningExpanded(String),
    /// Three or more successful calls to the same groupable tool, dispatched in
    /// one batch and cemented as a single block instead of one block each (see
    /// `Screen::flush_batch`). Never live: a group only exists once its whole
    /// batch has settled, so it is built at cement time and never revised.
    ///
    /// A distinct variant rather than a `ToolComplete` with a synthetic output,
    /// because `toolview`'s `tool_view`/`is_truncated` are keyed on
    /// `(name, output)` and would have to parse a fabricated payload — and
    /// because it keeps "a group exists only where a batch existed" structural,
    /// so `restore` cannot invent one.
    ToolGroup {
        name: String,
        /// At least `toolview::GROUP_MIN` members, in dispatch order.
        members: Vec<ToolGroupMember>,
    },
    /// The expansion companion for a `ToolGroup` — same append-only contract as
    /// [`LiveContent::ToolExpanded`]: a NEW cemented item, original untouched.
    ToolGroupExpanded {
        name: String,
        members: Vec<ToolGroupMember>,
    },
    /// A child view attached to the exact root delegate call that created it.
    /// The provider call id and issuing row remain identity metadata only and
    /// are not printed in the transcript.
    ChildAttachment {
        id: SubagentId,
        ordinal: u16,
        agent: String,
        title: String,
        issuing_message_id: MessageId,
        call_id: ToolCallId,
    },
    /// One concise outcome for a child run, shown in the parent transcript.
    ChildOutcome {
        ordinal: u16,
        title: String,
        follow_up: bool,
        status: pluto_engine::history::SubagentTerminalStatus,
    },
    Error(String),
    /// The result of rejecting a tool call, kept live until the agent emits
    /// the next durable event so the composer can show the compact feedback
    /// prompt without turning the rejection into ordinary transcript text.
    ApprovalRejected {
        name: String,
        args: String,
    },
    /// A prompt turn that stopped because one budget dimension ran out.
    ///
    /// Structured, not pre-formatted: a block needs the dimension, the numbers,
    /// and the recovery line as separate fields, and `LiveContent::Notice`
    /// cannot carry them. Keeping the payload typed is also what keeps the
    /// words out of `screen::agent` — the module that decides a turn stopped
    /// must not own how that is said.
    ///
    /// Only reachable with the `terminal-blocks` experiment on; with it off,
    /// `Screen::on_budget_exhausted` still cements the shipped `Notice`.
    BudgetExhausted {
        kind: BudgetKind,
        limit: u64,
        usage: BudgetUsage,
    },
    /// A durable turn-status remark, such as an empty provider response or an
    /// explicit interruption. Rendered in [`Theme::muted`], not as an error.
    /// Unlike `Error`, which lives in the live region, this cements on arrival
    /// so the explanation cannot vanish when the composer is restored.
    Notice(String),
    Echo(String),
    /// The durable first record of a terminal session. It is cemented before
    /// resumed history so resize replay can retain identity and orientation.
    SessionHeader(SessionHeaderMeta),
    /// A compact, append-only notification for a session preference change.
    SessionUpdate(String),
}

/// What the session header displays, resolved once before it is cemented.
///
/// The header is written to scrollback exactly once, so the renderer is handed
/// resolved content and never queries the model catalog, the filesystem, or the
/// environment at paint time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionHeaderMeta {
    /// Selected at session bootstrap, stable across reflows.
    pub tip: crate::ui::tips::Tip,
    /// Workspace directory, home-relative.
    pub workspace: String,
    /// Draw the wordmark with ASCII instead of box-drawing glyphs. A launch
    /// choice, carried here because the header is cemented once and the
    /// renderer must not consult the environment.
    pub ascii: bool,
}

/// Provider/model context attached only to the in-flight LLM spinner. Elapsed
/// time belongs to `Screen`: the same detail can survive a transition back to
/// the spinner, while the clock must be derived from the current render tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpinnerDetail {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) args: String,
    pub(crate) output: String,
    pub(crate) status: Option<ToolStatus>,
    /// The workspace the call ran under, so its row can drop the prefix every
    /// path in the session shares. Carried per call rather than read at render
    /// time because a restored session's rows belong to whatever workspace
    /// they were made in, which need not be the current one.
    pub(crate) workspace_root: Option<std::sync::Arc<std::path::Path>>,
}

impl ActivityCall {
    /// Whether this call renders a row of its own.
    ///
    /// `update_plan` does not while it is in flight or once it has succeeded:
    /// the live task panel is its rendering, and a row would restate a list the
    /// reader can already see. A failed or cancelled one does — the panel did
    /// not update, so the row is the only report of it.
    pub(crate) fn is_rail_visible(&self) -> bool {
        !is_hidden_task_update(&self.name, self.status)
    }

    /// Whether this call has useful information in the settled compact rail.
    /// Successful child receipts are represented by the child lifecycle row;
    /// incomplete and failed receipts remain actionable here.
    pub(crate) fn is_compact_visible(&self, children: &ChildIndex) -> bool {
        if !self.is_rail_visible() {
            return false;
        }
        if self.status.is_none()
            && toolview::KnownTool::parse(&self.name) == Some(toolview::KnownTool::SubagentResult)
        {
            return false;
        }
        self.status != Some(ToolStatus::Ok)
            || !toolview::subagent::is_successful_subagent_receipt(
                &self.name,
                &self.args,
                &self.output,
                children,
            )
    }
}

/// Keyed on `(name, status)` alone, deliberately.
///
/// This runs for every call, at three sites, on every repaint — the fold, the
/// rail's visible count, and the receipt. An earlier version also deserialized
/// the output to confirm it was a well-formed report, which put a `PlanReport`
/// parse and its allocations on the 80ms repaint path once per call per site.
/// The parse bought only the case of a *successful* call whose output is not a
/// report, which the engine cannot produce — `update_plan` returns a serialized
/// `PlanReport` or an error — and which `Screen::accept_task_list` already
/// warns about if a foreign transcript ever supplies one.
///
/// Deriving rather than storing keeps a restored session classifying old calls
/// exactly as this one does.
pub(crate) fn is_hidden_task_update(name: &str, status: Option<ToolStatus>) -> bool {
    toolview::KnownTool::parse(name) == Some(toolview::KnownTool::UpdatePlan)
        && match status {
            None | Some(ToolStatus::Ok) => true,
            Some(ToolStatus::Err | ToolStatus::Cancelled) => false,
        }
}

/// A safe-to-render phase before a tool call has complete arguments or may be
/// dispatched. This is intentionally closed: adding another pre-execution
/// status must choose its own rendering and lifecycle rather than reusing the
/// file-mutation wording by accident.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCallPreparation {
    FileMutation,
}

/// One in-flight tool call whose arguments are still streaming.
///
/// The class stays closed above and remains what chooses the wording; this
/// carries the volatile numbers beside it. `started_tick` lives in the payload
/// rather than on `Screen` so the meter measures *this* preparation: the turn
/// clock and the phase clock both include whatever reasoning preceded the call,
/// and a second call in the same batch needs its own zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparingCall {
    pub(crate) class: ToolCallPreparation,
    /// The wire name assembled so far. May be partial, and is classified by
    /// the renderer — the screen never turns it into words itself.
    pub(crate) tool: String,
    /// Bytes of argument JSON received so far. Never the arguments.
    pub(crate) args_bytes: usize,
    /// Turn-relative tick at which this preparation opened.
    pub(crate) started_tick: usize,
}

impl PreparingCall {
    pub(in crate::ui) fn new(
        class: ToolCallPreparation,
        tool: String,
        args_bytes: usize,
        started_tick: usize,
    ) -> Self {
        Self {
            class,
            tool,
            args_bytes,
            started_tick,
        }
    }

    /// Fold a fresh draft for the same tool into an open preparation, keeping
    /// its original start. A different tool is a new call and must reset the
    /// clock, so this reports whether it absorbed the update.
    pub(in crate::ui) fn absorb(&mut self, tool: &str, args_bytes: usize) -> bool {
        if self.tool != tool {
            return false;
        }
        // The provider re-sends a growing prefix, but a heartbeat can also
        // arrive out of order behind a retry; never let the meter run backwards.
        self.args_bytes = self.args_bytes.max(args_bytes);
        true
    }

    /// How long this preparation has been open, given the current turn tick.
    pub(crate) fn elapsed(&self, tick: usize) -> Duration {
        TICK_INTERVAL.saturating_mul(
            u32::try_from(tick.saturating_sub(self.started_tick)).unwrap_or(u32::MAX),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityState {
    pub(crate) reasoning: ReasoningState,
    pub(crate) calls: Vec<ActivityCall>,
    /// A safe, bounded status for a file tool whose arguments are still
    /// streaming. It is cleared before the real call enters `calls` and is
    /// deliberately excluded from `has_content`, so it can never cement as a
    /// fictional tool result.
    pub(crate) preparing: Option<PreparingCall>,
    /// The first complete reasoning sentence is stable for the whole segment.
    /// The reasoning state remains mutable because verbose expansion shows its
    /// latest sentence, but the compact rail must not churn while tools run.
    pub(crate) heading: Option<String>,
}

impl ActivityState {
    pub(in crate::ui) fn new() -> Self {
        Self {
            reasoning: ReasoningState::new(String::new()),
            calls: Vec::new(),
            preparing: None,
            heading: None,
        }
    }

    /// A rail reopened after its predecessor cemented at a batch boundary.
    /// It inherits the heading so the reader sees one continuing task, but not
    /// the reasoning, which now belongs to the cemented receipt.
    pub(in crate::ui) fn resumed(heading: Option<String>) -> Self {
        Self {
            reasoning: ReasoningState::new(String::new()),
            calls: Vec::new(),
            preparing: None,
            heading,
        }
    }

    pub(crate) fn push_reasoning(&mut self, chunk: &str) {
        self.reasoning.push_str(chunk);
        if self.heading.is_none() {
            self.heading = first_complete_headline(self.reasoning.text());
        }
    }

    /// Whether the compact record has received provider reasoning. Renderers
    /// use this phase fact without copying the reasoning body into status
    /// chrome, where it would defeat compact activity's disclosure policy.
    pub(crate) fn has_reasoning(&self) -> bool {
        !self.reasoning.text().trim().is_empty()
    }

    pub(in crate::ui) fn has_content(&self) -> bool {
        self.has_reasoning() || self.calls.iter().any(ActivityCall::is_rail_visible)
    }

    /// Hand the segment's thought over, leaving the activity with nothing
    /// derived from it.
    ///
    /// The heading goes with the text: it is the thought's first sentence, and
    /// a receipt that kept it would be captioned by words it no longer holds.
    /// Exactly one cemented item may hold a given thought — two would let
    /// `ctrl+o` reveal the same reasoning twice — so the caller is taking
    /// ownership, not copying.
    pub(in crate::ui) fn take_reasoning(&mut self) -> String {
        self.heading = None;
        std::mem::replace(&mut self.reasoning, ReasoningState::new(String::new()))
            .text()
            .to_string()
    }
}

/// Compact activity is independent from the transcript/zen chrome grammar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ActivityDetail {
    #[default]
    Compact,
    Verbose,
}

impl ActivityDetail {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Verbose => "verbose",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "compact" => Some(Self::Compact),
            "verbose" => Some(Self::Verbose),
            _ => None,
        }
    }
}

/// One call folded into a [`LiveContent::ToolGroup`]. No `status`: only
/// successful calls are ever grouped, so a group's marker is unconditionally ✓
/// and a failure always keeps its own row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolGroupMember {
    pub(crate) args: String,
    pub(crate) output: String,
}

/// Incrementally derived presentation state for an unstructured reasoning
/// stream. The parser advances only when chunks arrive; ordinary render ticks
/// read the cached headline without rescanning the full thought.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningState {
    text: String,
    headline: Option<String>,
    scan_position: usize,
    candidate_start: usize,
    visibility: ReasoningVisibility,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ReasoningVisibility {
    #[default]
    Expanded,
    Folded,
}

impl ReasoningState {
    pub(crate) fn new(chunk: String) -> Self {
        let mut state = Self {
            text: String::new(),
            headline: None,
            scan_position: 0,
            candidate_start: 0,
            visibility: ReasoningVisibility::Expanded,
        };
        state.push_str(&chunk);
        state
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn headline(&self) -> Option<&str> {
        self.headline.as_deref()
    }

    pub(crate) fn is_folded(&self) -> bool {
        self.visibility == ReasoningVisibility::Folded
    }

    pub(crate) fn toggle_visibility(&mut self) {
        self.visibility = match self.visibility {
            ReasoningVisibility::Expanded => ReasoningVisibility::Folded,
            ReasoningVisibility::Folded => ReasoningVisibility::Expanded,
        };
    }

    pub(crate) fn push_str(&mut self, chunk: &str) {
        self.text.push_str(chunk);
        while self.scan_position < self.text.len() {
            let current = self.text[self.scan_position..]
                .chars()
                .next()
                .expect("scan position is a character boundary");
            let next = self.scan_position + current.len_utf8();

            if current == '\n' {
                self.commit(self.candidate_start, self.scan_position);
                self.candidate_start = next;
            } else if current.is_whitespace() {
                let candidate = self.text[self.candidate_start..self.scan_position].trim_end();
                if matches!(candidate.chars().next_back(), Some('.' | '!' | '?')) {
                    self.commit(self.candidate_start, self.scan_position);
                    self.candidate_start = next;
                }
            }
            self.scan_position = next;
        }
    }

    fn commit(&mut self, start: usize, end: usize) {
        let normalized = normalize_headline(&self.text[start..end]);
        if !normalized.is_empty() {
            self.headline = Some(normalized);
        }
    }
}

impl From<String> for ReasoningState {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for ReasoningState {
    fn from(value: &str) -> Self {
        Self::new(value.to_string())
    }
}

fn normalize_headline(source: &str) -> String {
    let normalized = source.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut headline = normalized.as_str();
    while let Some((marker, rest)) = headline.split_once(' ') {
        let markdown_marker = marker.chars().all(|character| character == '#')
            || matches!(marker, "-" | "*" | "+" | ">");
        if !markdown_marker {
            break;
        }
        headline = rest.trim_start();
    }
    headline.to_string()
}

/// Find the first sentence boundary in the accumulated reasoning. The verbose
/// reasoning state intentionally keeps its latest headline, so the compact
/// segment needs this small forward-only view to avoid losing the first
/// sentence when one provider chunk contains several.
pub(crate) fn first_complete_headline(text: &str) -> Option<String> {
    let mut candidate_start = 0;
    for (index, character) in text.char_indices() {
        if character == '\n' {
            let candidate = normalize_headline(&text[candidate_start..index]);
            if is_work_headline(&candidate) {
                return Some(candidate);
            }
            candidate_start = index + character.len_utf8();
        } else if character.is_whitespace() {
            let candidate = text[candidate_start..index].trim_end();
            if matches!(candidate.chars().next_back(), Some('.' | '!' | '?')) {
                candidate_start = index + character.len_utf8();
                let normalized = normalize_headline(candidate);
                if is_work_headline(&normalized) {
                    return Some(normalized);
                }
            }
        }
    }
    None
}

/// Whether a reasoning sentence describes the *work* rather than the request.
///
/// Models routinely open by narrating the prompt back — "The user is asking me
/// to solve fibonacci in typescript." — and because the heading is pinned for
/// the whole segment, such a sentence would sit above the rail restating what
/// was already typed one line above it. Skipping these lets the pin land on the
/// first sentence that says something the user does not already know.
fn is_work_headline(candidate: &str) -> bool {
    // The sentence splitter breaks on `. `, which a period inside a quoted
    // string also matches, so a rejected sentence can be followed by a
    // fragment of itself — `fix that".` from a model quoting the prompt back.
    // A heading has to look like a sentence someone wrote: it starts with a
    // capital and says more than one word. This also drops bare
    // acknowledgements such as `Good.`, which are sentences but not headings.
    let mut characters = candidate.chars();
    if !characters
        .next()
        .is_some_and(|character| character.is_uppercase())
    {
        return false;
    }
    if candidate.split_whitespace().count() < 2 {
        return false;
    }
    const REQUEST_OPENERS: [&str; 6] = [
        "the user ",
        "user is ",
        "user wants ",
        "the request ",
        "they want ",
        "they are asking ",
    ];
    let lowered = candidate.to_lowercase();
    !REQUEST_OPENERS
        .iter()
        .any(|opener| lowered.starts_with(opener))
}

impl LiveContent {
    pub(crate) fn estimated_bytes(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::WaitingChildren => 0,
            Self::Spinner { label, detail } => {
                label.len()
                    + detail
                        .as_ref()
                        .map_or(0, |detail| detail.provider.len() + detail.model.len())
            }
            Self::ToolCallPreparation(preparing) => preparing.tool.len(),
            Self::Markdown(text)
            | Self::ReasoningExpanded(text)
            | Self::Error(text)
            | Self::Notice(text)
            | Self::Echo(text)
            | Self::SessionUpdate(text) => text.len(),
            Self::Reasoning(reasoning) => reasoning.text.len(),
            Self::ThoughtReceipt { thought, .. } => thought.len(),
            Self::Activity(activity)
            | Self::ActivityReceipt(activity)
            | Self::ActivityExpanded(activity) => activity.estimated_bytes(),
            Self::ToolComplete {
                name, args, output, ..
            }
            | Self::ToolExpanded { name, args, output } => name.len() + args.len() + output.len(),
            Self::ToolGroup { name, members } | Self::ToolGroupExpanded { name, members } => {
                name.len()
                    + members
                        .iter()
                        .map(|member| member.args.len() + member.output.len())
                        .sum::<usize>()
            }
            Self::ChildAttachment {
                id,
                agent,
                title,
                call_id,
                ..
            } => id.to_string().len() + agent.len() + title.len() + call_id.as_str().len(),
            Self::ChildOutcome { title, .. } => title.len(),
            Self::ApprovalRejected { name, args } => name.len() + args.len(),
            Self::BudgetExhausted { .. } => 0,
            Self::SessionHeader(header) => header.tip.text().len() + header.workspace.len(),
        }
    }

    pub(crate) fn truncate_child_text(&mut self, max_bytes: usize) -> bool {
        match self {
            Self::Markdown(text)
            | Self::ReasoningExpanded(text)
            | Self::Error(text)
            | Self::Notice(text)
            | Self::Echo(text)
            | Self::SessionUpdate(text) => truncate_tail(text, max_bytes),
            Self::Reasoning(reasoning) => {
                let (text, truncated) = tail_text(&reasoning.text, max_bytes);
                if truncated {
                    *reasoning = ReasoningState::new(text);
                }
                truncated
            }
            Self::ThoughtReceipt { thought, .. } => truncate_tail(thought, max_bytes),
            Self::Activity(activity)
            | Self::ActivityReceipt(activity)
            | Self::ActivityExpanded(activity) => activity.truncate_child_text(max_bytes),
            Self::ToolComplete { args, output, .. } | Self::ToolExpanded { args, output, .. } => {
                let args_truncated = truncate_tail(args, max_bytes / 4);
                let output_truncated = truncate_tail(output, max_bytes.saturating_sub(args.len()));
                args_truncated || output_truncated
            }
            Self::ToolGroup { members, .. } | Self::ToolGroupExpanded { members, .. } => {
                let mut truncated = false;
                for member in members {
                    truncated |= truncate_tail(&mut member.args, max_bytes / 4);
                    truncated |= truncate_tail(&mut member.output, max_bytes / 2);
                }
                truncated
            }
            Self::ApprovalRejected { args, .. } => truncate_tail(args, max_bytes),
            Self::Empty
            | Self::Spinner { .. }
            | Self::WaitingChildren
            | Self::ToolCallPreparation(_)
            | Self::BudgetExhausted { .. }
            | Self::ChildAttachment { .. }
            | Self::ChildOutcome { .. }
            | Self::SessionHeader(_) => false,
        }
    }
}

impl ActivityState {
    fn estimated_bytes(&self) -> usize {
        self.reasoning.text.len()
            + self
                .calls
                .iter()
                .map(|call| call.id.len() + call.name.len() + call.args.len() + call.output.len())
                .sum::<usize>()
    }

    fn truncate_child_text(&mut self, max_bytes: usize) -> bool {
        let mut truncated = false;
        let (reasoning, reasoning_truncated) = tail_text(self.reasoning.text(), max_bytes / 2);
        if reasoning_truncated {
            self.reasoning = ReasoningState::new(reasoning);
            truncated = true;
        }
        let mut remaining = max_bytes.saturating_sub(self.reasoning.text.len());
        while self.calls.len() > 16 || self.estimated_bytes() > max_bytes {
            if self.calls.len() <= 1 {
                break;
            }
            self.calls.remove(0);
            truncated = true;
        }
        for call in self.calls.iter_mut().rev() {
            let allowed = remaining.min(max_bytes / 4);
            truncated |= truncate_tail(&mut call.args, allowed / 4);
            truncated |= truncate_tail(&mut call.output, allowed);
            remaining = remaining.saturating_sub(call.args.len() + call.output.len());
        }
        truncated
    }
}

fn truncate_tail(value: &mut String, max_bytes: usize) -> bool {
    let (tail, truncated) = tail_text(value, max_bytes);
    if truncated {
        *value = tail;
    }
    truncated
}

fn tail_text(value: &str, max_bytes: usize) -> (String, bool) {
    const MARKER: &str = "… earlier child output omitted …\n";
    if value.len() <= max_bytes {
        return (value.to_string(), false);
    }
    let marker = if max_bytes >= MARKER.len() {
        MARKER
    } else {
        ""
    };
    let tail_budget = max_bytes.saturating_sub(marker.len());
    let mut start = value.len().saturating_sub(tail_budget);
    while !value.is_char_boundary(start) {
        start += 1;
    }
    (format!("{marker}{}", &value[start..]), true)
}

impl LiveContent {
    /// The children this block's rows name by id, and so must be joined to
    /// child facts before it cements.
    ///
    /// Asked of the content rather than listed at each cement site, so a block
    /// kind that starts naming children is joined everywhere at once. An
    /// activity receipt holds many calls and answers for all of them.
    pub(crate) fn named_children(&self) -> Vec<String> {
        let of_call = toolview::named_children;
        match self {
            LiveContent::ToolComplete {
                name, args, output, ..
            }
            | LiveContent::ToolExpanded { name, args, output } => of_call(name, args, output),
            LiveContent::Activity(activity)
            | LiveContent::ActivityReceipt(activity)
            | LiveContent::ActivityExpanded(activity) => activity
                .calls
                .iter()
                .flat_map(|call| of_call(&call.name, &call.args, &call.output))
                .collect(),
            // A group only ever folds `CallClass::Explore` calls, which a
            // subagent call is not; every other block names no child by id.
            // `ChildAttachment` carries the ordinal and agent it renders.
            _ => Vec::new(),
        }
    }

    /// Whether this block shows less than it holds, and so carries a `#n`
    /// ordinal and an expand hint. The single definition used by `/expand`
    /// selection, ordinal numbering, and the renderer.
    ///
    /// Three ways to hold back content: a completed tool whose body exceeds its
    /// render budget, one whose headline elided a long target (a `bash` command
    /// past `toolview::MAX_TARGET_COLUMNS`), and a group, which hides the bodies
    /// of every call it folded. A group needs no predicate — it is never smaller
    /// than `toolview::GROUP_MIN`, so it always hides at least three outputs.
    ///
    /// `children` is the facts the block renders with, because a joined target
    /// and a shortened id are different widths. A cemented block asks through
    /// [`CementedItem::is_expandable_tool`], which supplies its own frozen set.
    ///
    /// Both tool routes are width-free, which is the invariant that keeps
    /// `/expand <n>` numbering stable across a resize.
    pub(crate) fn is_expandable_tool(&self, children: &ChildIndex) -> bool {
        match self {
            LiveContent::ToolComplete {
                name,
                args,
                output,
                status,
            } if *status == pluto_engine::agent::ToolStatus::Ok
                && crate::ui::toolview::subagent::is_successful_subagent_receipt(
                    name, args, output, children,
                ) =>
            {
                false
            }
            LiveContent::ToolComplete {
                name, args, output, ..
            } => is_truncated(name, args, output, children),
            LiveContent::ToolGroup { .. } => true,
            LiveContent::ActivityReceipt(activity) => {
                activity.has_reasoning()
                    || activity
                        .calls
                        .iter()
                        .any(|call| call.is_compact_visible(children))
            }
            _ => false,
        }
    }

    /// Whether this block holds reasoning the reader cannot fully see, and so
    /// is a candidate for `ctrl+o`.
    ///
    /// A live window is clippable only when it overflows. The renderer's window
    /// is width-dependent and the model is width-free, so this asks the
    /// width-free question the model can answer soundly: does the text overflow
    /// the window even at the narrowest width a transcript renders at? Wrapping
    /// only ever produces fewer rows as the terminal widens, so a `false` here
    /// means "never clipped, at any width" — never a thought silently stuck
    /// behind a key that does nothing. A thought receipt shows a duration and
    /// none of the text, so it qualifies whenever it holds any.
    pub(crate) fn is_expandable_reasoning(&self) -> bool {
        match self {
            LiveContent::Reasoning(reasoning) => {
                super::policy::reasoning_may_clip(reasoning.text())
            }
            LiveContent::ThoughtReceipt { thought, .. } => !thought.trim().is_empty(),
            _ => false,
        }
    }
}

/// The expansion companion for a clipped block, or `None` for a block that
/// shows everything it holds. Shared by `ctrl+o` and `/expand <n>` so the two
/// entry points cannot disagree about what expanding something produces.
pub(crate) fn expansion_of(content: &LiveContent) -> Option<LiveContent> {
    match content {
        LiveContent::ToolComplete {
            name, args, output, ..
        } => Some(LiveContent::ToolExpanded {
            name: name.clone(),
            args: args.clone(),
            output: output.clone(),
        }),
        LiveContent::ToolGroup { name, members } => Some(LiveContent::ToolGroupExpanded {
            name: name.clone(),
            members: members.clone(),
        }),
        LiveContent::Reasoning(reasoning) => {
            Some(LiveContent::ReasoningExpanded(reasoning.text().to_string()))
        }
        LiveContent::ThoughtReceipt { thought, .. } => {
            Some(LiveContent::ReasoningExpanded(thought.clone()))
        }
        LiveContent::ActivityReceipt(activity) => {
            Some(LiveContent::ActivityExpanded(activity.clone()))
        }
        _ => None,
    }
}

/// Where a cemented block sits in its turn's rail — the `╭─ │ ╰` gutter that
/// ties one `AgentEvent::ToolBatch` roster together.
///
/// `None` for anything that stands on its own: a lone call, streamed text, an
/// expansion companion, a restored transcript. A rail exists only where a batch
/// cemented two or more blocks at once, which is also the only moment the whole
/// roster is known (see `Screen::flush_batch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rail {
    /// The first block, under a `╭─ {calls} calls` header. Counts *calls*, not
    /// blocks: a turn that read four files and searched twice says `6 calls`
    /// however many of those collapsed into a group.
    Opening {
        calls: usize,
    },
    Inside,
    Closing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CementedItem {
    pub(crate) id: u64,
    pub(crate) content: LiveContent,
    /// Set only by `flush_batch`; see [`Rail`].
    pub(crate) rail: Option<Rail>,
    /// The child facts the subagent rows in this block need, frozen when the
    /// block cemented.
    ///
    /// Empty for every block that names no child — which is almost all of
    /// them. It lives on the item rather than inside the content variants
    /// because the content is also the live region's, where the facts are read
    /// fresh; only a *cemented* row has to stop changing.
    pub(crate) children: ChildIndex,
}

impl CementedItem {
    /// A block with no turn rail — everything but a multi-block batch.
    pub(crate) fn new(id: u64, content: LiveContent) -> Self {
        Self {
            id,
            content,
            rail: None,
            children: ChildIndex::default(),
        }
    }

    /// Whether this block continues the rail its predecessor opened, and so
    /// must not be pushed away from it by the usual one-row block separator.
    pub(crate) fn continues_rail(&self) -> bool {
        matches!(self.rail, Some(Rail::Inside | Rail::Closing))
    }

    /// [`LiveContent::is_expandable_tool`] for this block, answered with the
    /// facts it cemented with.
    ///
    /// Every caller holds the item, and the index changes the answer: a joined
    /// `#2 reviewer` and a shortened id are different widths, so asking
    /// without it would number `/expand` from a row the renderer did not
    /// produce.
    pub(crate) fn is_expandable_tool(&self) -> bool {
        self.content.is_expandable_tool(&self.children)
    }
}

/// Byte offset of the last point in `markdown` that can be cut without
/// changing how either side renders, or `None` when there is no such point.
///
/// Only a blank line qualifies, and only when it is outside a fenced code block
/// and the content resuming after it does not open a list. A blank line inside
/// a fence is ordinary code; a blank line before a list item may be separating
/// the items of one loose list, and cutting there restarts its numbering.
///
/// A trailing blank line is never a boundary: the stream has not yet shown what
/// follows it, and that could be the header of a table whose body would then
/// land on the other side of the cut.
pub(crate) fn paragraph_boundary(markdown: &str) -> Option<usize> {
    let mut fenced = false;
    let mut boundary = None;
    let mut candidate = None;
    let mut offset = 0usize;
    for line in markdown.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            candidate = None;
        } else if trimmed.is_empty() {
            if !fenced {
                // Later blank lines supersede earlier ones: cut as late as
                // possible so the live tail stays small.
                candidate = Some(offset + line.len());
            }
        } else if let Some(at) = candidate.take() {
            // The first content after a blank line is what decides whether that
            // blank line was safe to cut at.
            if !opens_list_item(trimmed) {
                boundary = Some(at);
            }
        }
        offset += line.len();
    }
    boundary
}

/// Whether `line` opens a bulleted or numbered list item.
fn opens_list_item(line: &str) -> bool {
    if ["- ", "* ", "+ "].iter().any(|dash| line.starts_with(dash)) {
        return true;
    }
    line.split_once(". ").is_some_and(|(ordinal, _)| {
        !ordinal.is_empty() && ordinal.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// A dispatched tool call that has not resolved yet.
///
/// Keyed by the engine's call id, because `spawn_tool_task` runs calls
/// concurrently. A single in-flight slot cannot represent that: a second
/// dispatch orphaned the first as a spinner row that never resolved, the first result
/// was cemented under the second call's name and arguments, and the second
/// result — finding nothing to pair with — was discarded silently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunningTool {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) args: String,
    /// Dispatch ordinal, so a held batch can cement in the order the model
    /// asked for rather than the order the calls happened to finish in.
    pub(crate) seq: u64,
}

/// A call that has resolved but is being held until its batch closes.
///
/// Cement is written to scrollback once and never revised, so a group cannot be
/// assembled from rows already written: every result of a groupable batch waits
/// here until the roster is complete and `flush_batch` can decide what collapses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettledTool {
    pub(crate) id: String,
    pub(crate) seq: u64,
    pub(crate) name: String,
    pub(crate) args: String,
    pub(crate) output: String,
    pub(crate) status: ToolStatus,
    /// Cleared when the result could not be paired with its dispatch, which
    /// keeps it out of any group — a call whose arguments are unknown cannot
    /// contribute a target to a group's summary line.
    pub(crate) groupable: bool,
}

/// One call in the live verbose tool rail. `status` is `None` while the call
/// is still running and `Some` once a held batch result has arrived, so the
/// row's marker updates in place before the batch cements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveToolRow {
    pub(crate) name: String,
    pub(crate) args: String,
    pub(crate) status: Option<ToolStatus>,
}
