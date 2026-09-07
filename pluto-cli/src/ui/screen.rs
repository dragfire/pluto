//! `Screen` — the centralized UI state the reducer owns, and its transitions.
//!
//! Named for the type rather than "model", which in this crate already means an
//! LLM: `model_picker` chooses one, `Screen::model` holds the active id, and
//! `MODEL_SELECT_COMMAND` selects it. A file called `model.rs` whose `self.model`
//! referred to something else cost a beat on every read.
//!
//! Agent-event transitions live in [`agent`]; everything else — composer,
//! palette, transcript, modals, session — is here.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use crate::ui::command::{
    AGENT_SELECT_COMMAND, ArgumentSchema, AvailabilityReason, CLEAR_COMMAND, CommandAvailability,
    CommandDescriptor, CommandId, CommandParseError, CommandPath, CommandRegistry, CompletionItem,
    MODEL_SELECT_COMMAND, PROVIDER_ADD_COMMAND, RESUME_COMMAND, STATUSLINE_COMMAND,
};
use crate::ui::components::transcript::reasoning_may_clip;
use crate::ui::toolview::{self, is_truncated};

#[cfg(test)]
use crate::ui::command::test_registry;
use pluto_engine::agent::{ApprovalCall, ApprovalDecision, BudgetKind, BudgetUsage, ToolStatus};
use pluto_engine::agent::{
    MAX_PENDING_STEER_BYTES, MAX_PENDING_STEERS, SteerId, SteerRejection, SteerRequest,
};
use pluto_engine::config::{ModelDescriptor, ReasoningEffort};
use pluto_engine::history::{HistoryEntry, Message as StoredMessage, Role, ToolOutcome};
use pluto_engine::models::{ProviderRefreshStatus, RefreshReport};
use pluto_engine::tools::{DiffError, DiffOutcome, PlanReport};

use crate::ui::agent_picker::{AgentChoice, AgentPickerState};
use crate::ui::contract::{Key, PlanHandoffChoice, SessionLaunch, TICK_INTERVAL, UiEffect};
use crate::ui::modal::{Modal, ModalStack};
use crate::ui::model_picker::{ModelChoice, ModelPickerState, ProviderFreshness, RefreshSnapshot};
use crate::ui::overlay::{OverlayAction, OverlayState};
use crate::ui::permissions_picker::{GrantChoice, PermissionsPickerState};
use crate::ui::plan::PlanHandoffState;
use crate::ui::provider_setup::{ProviderOption, ProviderSetupState};
use crate::ui::session_picker::{SessionChoice, SessionPickerState};
use crate::ui::task_list::TaskListState;
use crate::ui::transcript::Transcript;

mod agent;

/// After this much silence, a rendered activity state must describe the lack
/// of a model update rather than keep animating as though work were observable.
/// This is presentation-only; the engine's independently configurable watchdog
/// decides when an actually stalled request becomes an error.
pub(crate) const MODEL_UPDATE_QUIET_AFTER: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveContent {
    Empty,
    Spinner {
        label: String,
        detail: Option<SpinnerDetail>,
    },
    /// A provider has named a file-mutation tool but has not yet completed its
    /// arguments, so it cannot be approved or executed. Volatile only: this
    /// must never become transcript history.
    ToolCallPreparation(PreparingCall),
    Markdown(String),
    Reasoning(ReasoningState),
    /// A compact record of reasoning that was collapsed when answer tokens
    /// arrived. Keeping it cemented avoids rendering the same thought both as
    /// a full live window and as a receipt.
    ThoughtReceipt(Duration),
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
    SessionHeader {
        session_id: String,
        model: String,
        tip: String,
    },
    /// A compact, append-only notification for a session preference change.
    SessionUpdate(String),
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
        Screen::elapsed_for_tick(tick.saturating_sub(self.started_tick))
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
}

impl ReasoningState {
    pub(crate) fn new(chunk: String) -> Self {
        let mut state = Self {
            text: String::new(),
            headline: None,
            scan_position: 0,
            candidate_start: 0,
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
fn first_complete_headline(text: &str) -> Option<String> {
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
    /// Both tool routes are width-free, which is the invariant that keeps
    /// `/expand <n>` numbering stable across a resize.
    pub(crate) fn is_expandable_tool(&self) -> bool {
        match self {
            LiveContent::ToolComplete {
                name, args, output, ..
            } => is_truncated(name, args, output),
            LiveContent::ToolGroup { .. } => true,
            LiveContent::ActivityReceipt(_) => true,
            _ => false,
        }
    }

    /// Whether this is a reasoning block the 3-row window can clip, and so a
    /// candidate for `ctrl+o`. The renderer's window is width-dependent and the
    /// model is width-free, so this asks the width-free question the model can
    /// answer soundly: does the text overflow the window even at the narrowest
    /// width a transcript renders at? Wrapping only ever produces fewer rows as
    /// the terminal widens, so a `false` here means "never clipped, at any
    /// width" — never a thought silently stuck behind a key that does nothing.
    pub(crate) fn is_clippable_reasoning(&self) -> bool {
        match self {
            LiveContent::Reasoning(reasoning) => reasoning_may_clip(reasoning.text()),
            _ => false,
        }
    }
}

/// The expansion companion for a clipped block, or `None` for a block that
/// shows everything it holds. Shared by `ctrl+o` and `/expand <n>` so the two
/// entry points cannot disagree about what expanding something produces.
pub(in crate::ui) fn expansion_of(content: &LiveContent) -> Option<LiveContent> {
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
        LiveContent::ActivityReceipt(activity) => {
            Some(LiveContent::ActivityExpanded(activity.clone()))
        }
        _ => None,
    }
}

/// The terminal layout and presentation grammar has two modes:
/// - `Transcript`: full chrome — `›` echo prefix, `∴` reasoning, boxed input,
///   status line, tool output bodies.
/// - `Zen`: whitespace-lean — no input box chrome, no ordinary status line,
///   reasoning hidden, tool output bodies suppressed (summaries only). The
///   automatic-approval security indicator remains visible when active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiLayout {
    Transcript,
    Zen,
}

impl UiLayout {
    pub fn label(self) -> &'static str {
        match self {
            UiLayout::Transcript => "transcript",
            UiLayout::Zen => "zen",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            // Legacy labels from the classic/hybrid/zen era map to Transcript.
            "transcript" | "classic" | "hybrid" => Some(UiLayout::Transcript),
            "zen" => Some(UiLayout::Zen),
            _ => None,
        }
    }

    pub fn cycle(self) -> Self {
        match self {
            UiLayout::Transcript => UiLayout::Zen,
            UiLayout::Zen => UiLayout::Transcript,
        }
    }

    /// Zen suppresses reasoning blocks.
    pub fn shows_reasoning(self) -> bool {
        !matches!(self, UiLayout::Zen)
    }

    /// Zen suppresses tool output bodies, keeping only the summary line.
    pub fn shows_tool_output(self) -> bool {
        !matches!(self, UiLayout::Zen)
    }

    /// Zen renders the input without the rounded box chrome.
    pub fn shows_input_chrome(self) -> bool {
        !matches!(self, UiLayout::Zen)
    }

    /// Zen suppresses ordinary status segments. Security indicators are
    /// rendered by the layout when they are active.
    pub fn shows_status(self) -> bool {
        !matches!(self, UiLayout::Zen)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusLine {
    Agent,
    Layout,
    Context,
    Input,
    Output,
    Model,
    Approval,
}

impl StatusLine {
    pub const ALL: [Self; 7] = [
        Self::Agent,
        Self::Layout,
        Self::Context,
        Self::Input,
        Self::Output,
        Self::Model,
        Self::Approval,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Layout => "layout",
            Self::Context => "context",
            Self::Input => "input",
            Self::Output => "output",
            Self::Model => "model",
            Self::Approval => "approval",
        }
    }

    /// Parse a configured segment name.
    ///
    /// `"mode"` is accepted as a legacy alias for `agent`: the segment was
    /// renamed when the cosmetic plan/build toggle became a real agent switch,
    /// and an existing `[ui] statusline` on disk still spells it the old way.
    /// The next persist rewrites it as `"agent"`.
    pub fn from_label(label: &str) -> Option<Self> {
        if label == "mode" {
            tracing::debug!("accepted the legacy status-line segment name 'mode' as 'agent'");
            return Some(Self::Agent);
        }
        Self::ALL.into_iter().find(|status| status.label() == label)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusLineConfig {
    order: [StatusLine; 7],
    visible: u8,
}

impl Default for StatusLineConfig {
    fn default() -> Self {
        Self {
            order: StatusLine::ALL,
            visible: u8::MAX >> (u8::BITS as usize - StatusLine::ALL.len()),
        }
    }
}

impl StatusLineConfig {
    pub fn from_labels(labels: Option<&[String]>) -> Self {
        Self::from_labels_with_order(labels, None)
    }

    pub fn from_labels_with_order(
        labels: Option<&[String]>,
        configured_order: Option<&[String]>,
    ) -> Self {
        let Some(labels) = labels else {
            return Self::default();
        };
        let mut order = Vec::with_capacity(StatusLine::ALL.len());
        let source = configured_order.unwrap_or(labels);
        for name in source {
            if let Some(status) = StatusLine::from_label(name)
                && !order.contains(&status)
            {
                order.push(status);
            }
        }
        let missing = StatusLine::ALL
            .into_iter()
            .filter(|status| !order.contains(status))
            .collect::<Vec<_>>();
        order.extend(missing);
        let mut config = Self {
            order: order.try_into().unwrap_or(StatusLine::ALL),
            visible: 0,
        };
        for status in StatusLine::ALL {
            config.set(
                status,
                labels
                    .iter()
                    .any(|label| StatusLine::from_label(label) == Some(status)),
            );
        }
        config
    }
    pub fn is_visible(self, status: StatusLine) -> bool {
        self.visible & (1 << status as u8) != 0
    }
    pub fn set(&mut self, status: StatusLine, visible: bool) {
        let bit = 1 << status as u8;
        if visible {
            self.visible |= bit;
        } else {
            self.visible &= !bit;
        }
    }
    pub fn labels(self) -> impl Iterator<Item = &'static str> {
        self.order
            .into_iter()
            .filter(move |status| self.is_visible(*status))
            .map(StatusLine::label)
    }
    pub fn order(self) -> impl Iterator<Item = StatusLine> {
        self.order.into_iter()
    }
    fn at(self, index: usize) -> StatusLine {
        self.order[index.min(self.order.len() - 1)]
    }
    fn move_entry(&mut self, index: &mut usize, delta: isize) {
        let target = (*index as isize + delta).clamp(0, self.order.len() as isize - 1) as usize;
        if target != *index {
            self.order.swap(*index, target);
            *index = target;
        }
    }
}

/// Default context window (tokens) used when no configured limit is supplied.
pub const DEFAULT_CONTEXT_LIMIT: u32 = 200_000;

/// Body-line budget for an opaque `ToolComplete` item. Longer bodies are
/// truncated at render time (see `components::transcript::render_tool`); the
/// full output is reachable via `/expand` / `ctrl+o`, which cements a new
/// `ToolExpanded` item. A mutation has no budget — its diff always renders
/// whole. Defined in `toolview`, which owns how a result is laid out, and
/// re-exported here for the existing import sites.
pub use crate::ui::toolview::MAX_TOOL_BODY_LINES;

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
}

impl CementedItem {
    /// A block with no turn rail — everything but a multi-block batch.
    pub(crate) fn new(id: u64, content: LiveContent) -> Self {
        Self {
            id,
            content,
            rail: None,
        }
    }

    /// Whether this block continues the rail its predecessor opened, and so
    /// must not be pushed away from it by the usual one-row block separator.
    pub(crate) fn continues_rail(&self) -> bool {
        matches!(self.rail, Some(Rail::Inside | Rail::Closing))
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
pub(in crate::ui) fn paragraph_boundary(markdown: &str) -> Option<usize> {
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

/// One row of the in-flight tool display: either a single call, or a collapsed
/// count of calls to the same tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LiveToolRow {
    Individual { name: String, args: String },
    Group { name: String, count: usize },
}

/// Cursor state for the open slash-command palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteState {
    /// Path of groups (or the command path while selecting an enum value).
    pub path: CommandPath,
    /// Index into the current filtered candidate list.
    pub selected: usize,
    /// Stable row identity retained across filtering and refreshes.
    pub selected_key: Option<CompletionItem>,
    /// Command whose enum values are currently being completed.
    pub argument_command: Option<CommandId>,
    /// True when Esc explicitly hid the palette for the current input.
    pub dismissed: bool,
    pub statusline_editor: bool,
}

/// The closed set of actions shown while a tool call awaits approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalAction {
    AllowOnce,
    AllowSession,
    AllowWorkspace,
    Reject,
    RejectWithFeedback,
}

impl ApprovalAction {
    pub const COUNT: usize = 5;

    /// Every action, in the order they are offered.
    ///
    /// The renderer iterates this rather than listing the variants again:
    /// a second spelling of the order is a second place to forget a variant,
    /// and one that would show a shorter menu without failing to compile.
    pub const ALL: [Self; Self::COUNT] = [
        Self::AllowOnce,
        Self::AllowSession,
        Self::AllowWorkspace,
        Self::Reject,
        Self::RejectWithFeedback,
    ];

    pub fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::AllowOnce),
            1 => Some(Self::AllowSession),
            2 => Some(Self::AllowWorkspace),
            3 => Some(Self::Reject),
            4 => Some(Self::RejectWithFeedback),
            _ => None,
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Self::AllowOnce => 0,
            Self::AllowSession => 1,
            Self::AllowWorkspace => 2,
            Self::Reject => 3,
            Self::RejectWithFeedback => 4,
        }
    }

    /// Ordered least-durable first, so the cheapest answer is the one under
    /// the cursor when the list opens and the durable one takes a deliberate
    /// keystroke to reach.
    pub const fn label(self) -> &'static str {
        match self {
            Self::AllowOnce => "Approve once",
            Self::AllowSession => "Approve for this session",
            Self::AllowWorkspace => "Approve for this project (8h)",
            Self::Reject => "Reject",
            Self::RejectWithFeedback => "Reject with feedback",
        }
    }
}

/// The immutable request details plus the current list selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalState {
    request_id: String,
    calls: Vec<ApprovalCall>,
    selected: usize,
}

impl ApprovalState {
    pub(crate) fn new(request_id: String, calls: Vec<ApprovalCall>) -> Self {
        Self {
            request_id,
            calls,
            selected: 0,
        }
    }

    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    pub fn calls(&self) -> &[ApprovalCall] {
        &self.calls
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn selected_action(&self) -> ApprovalAction {
        ApprovalAction::from_index(self.selected).unwrap_or(ApprovalAction::AllowOnce)
    }
}

fn rejected_approval(calls: &[ApprovalCall]) -> LiveContent {
    let Some(call) = calls.first() else {
        return LiveContent::ApprovalRejected {
            name: "tool".to_string(),
            args: String::new(),
        };
    };
    LiveContent::ApprovalRejected {
        name: call.name.clone(),
        args: call.args.clone(),
    }
}

/// A confirmed action that the reducer can turn into an external effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApprovalResolution {
    pub(crate) request_id: String,
    pub(crate) decision: ApprovalDecision,
}

/// The composer's availability. A plain `bool` would let "accepting a
/// submission while a cancel is outstanding" compile silently; this makes the
/// three real states — nothing running, a turn running, a turn being torn
/// down — explicit so the reducer can match on them instead of layering a
/// second boolean guard on top of `busy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyState {
    /// No turn in progress; the composer accepts a submission.
    Idle,
    /// A turn is running; the composer is locked.
    Busy,
    /// Escape was pressed and the engine has been asked to stop, but it has
    /// not yet confirmed (`AgentEvent::PromptTurnCancelled`) — the old task may
    /// still be mid-flight and could still emit events. The composer stays
    /// locked here too: accepting a submission now would race the still-live
    /// task and, per `transition`'s `AwaitingLlm` arm, get silently dropped
    /// by the engine rather than started.
    Cancelling,
}

fn steer_rejection_message(reason: SteerRejection) -> &'static str {
    match reason {
        SteerRejection::NoActivePromptTurn => {
            "The prompt turn ended before this steer was accepted"
        }
        SteerRejection::DuplicateId => "This steer was already submitted",
        SteerRejection::QueueLimit => "The pending steer limit was reached",
        SteerRejection::ByteLimit => "The pending steer byte limit was reached",
        SteerRejection::PromptTurnCancelled => "Pending steer restored after cancellation",
        SteerRejection::PromptTurnTerminated => {
            "Pending steer restored because the prompt turn ended"
        }
        SteerRejection::PersistenceFailed => "Pending steer restored after a history write failed",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingSteer {
    pub(crate) id: SteerId,
    pub(crate) text: String,
}

/// Session-scoped recall of submitted prompts, readline-style: Up walks
/// toward older entries, Down walks back toward the live draft.
///
/// Owned here rather than in a component because it is single-model state with
/// a lifecycle tied to the composer and the two submission funnels
/// (`submit_input` / `submit_steer`) — the same reason palette state lives on
/// `Screen`. Never persisted; a fresh run starts with empty recall.
const MAX_PROMPT_HISTORY: usize = 100;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct PromptHistory {
    /// Oldest → newest. Each entry is a finished submission, deduplicated
    /// against the immediately previous one (bash's `ignoredups`).
    entries: Vec<String>,
    /// `Some(index)` while the user is browsing recalled entries; `None` means
    /// the composer is live and `draft` holds nothing.
    position: Option<usize>,
    /// The composer contents saved when browsing began, restored once Down
    /// walks past the newest entry.
    draft: String,
}

impl PromptHistory {
    /// End an in-progress browse without changing the remembered entries.
    ///
    /// Clearing or handing the composer to another UI flow must not leave a
    /// cursor pointing into the old input session: the next Up should start at
    /// the newest entry, and Down must not resurrect the discarded draft.
    fn reset_browsing(&mut self) {
        self.position = None;
        self.draft.clear();
    }

    /// Remember a finished submission. Whitespace-only text and a repeat of
    /// the immediately previous entry are skipped; a submission always ends
    /// browsing, so any saved draft is discarded.
    fn record(&mut self, text: &str) {
        self.reset_browsing();
        if text.trim().is_empty() {
            return;
        }
        if self.entries.last().is_some_and(|last| last == text) {
            return;
        }
        self.entries.push(text.to_string());
        if self.entries.len() > MAX_PROMPT_HISTORY {
            self.entries.remove(0);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    /// Cemented scrollback, the live region, and the bookkeeping that governs
    /// what may cross between them. See `ui::transcript`.
    transcript: Transcript,
    /// Prompt tokens of the most recent call — how full the model's context
    /// window currently is. Distinct from `input_tokens`, which totals the
    /// session's spend.
    context_tokens: u64,
    input: String,
    pending_steers: Vec<PendingSteer>,
    steer_notice: Option<String>,
    restored_steer_prefix_bytes: usize,
    input_tokens: u64,
    output_tokens: u64,
    /// The active agent's name, shown in the status line and persisted as
    /// `[agent] active` on switch. Unlike the `Mode` enum it replaced, this is
    /// only ever set from an engine `AgentSwitchAccepted` — the UI never
    /// decides on its own that the agent changed.
    agent: String,
    /// Agent the engine has queued to apply at the end of the current turn.
    /// Rendered next to the active one so a deferred switch is visible rather
    /// than looking like a dropped keystroke.
    pub(crate) queued_agent: Option<String>,
    agent_choices: Vec<AgentChoice>,
    provider_choices: Vec<ProviderOption>,
    pending_agent_switch: Option<AgentSwitchIntent>,
    queued_agent_persist: Option<bool>,
    pending_plan_handoff: Option<crate::ui::contract::PlanArtifact>,
    task_list: Option<TaskListState>,
    task_list_clear_pending: bool,
    /// The active model id (e.g. `opencode/deepseek-v4-flash-free`), surfaced in
    /// the status line and written back as `default_model` on switch. Empty when
    /// none is set (unit-test screens). Purely display/session state.
    model: String,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    /// Whether this run resolves host-execution requirements automatically.
    /// It is display-only state; the engine owns the actual policy decision.
    pub(crate) auto_approve: bool,
    model_choices: Vec<ModelChoice>,
    model_provider_names: Vec<String>,
    model_refresh_enabled: bool,
    model_refreshing: bool,
    model_refresh: RefreshSnapshot,
    /// Wall clock, in Unix seconds, as of the last tick. Model freshness is a
    /// wall-clock fact — the cache records when a provider was enumerated,
    /// across launches — so it cannot be derived from `tick`, which counts
    /// animation frames and only advances while busy. Held here rather than
    /// read in the view so a golden renders one fixed instant.
    now_unix: u64,
    model_no_longer_listed: bool,
    /// The durable session this runtime is bound to, anchored by the header.
    /// Empty before `start_session`. Used to mark the current row in the
    /// `/resume` picker and to omit the current session when listing resumes.
    session_id: String,
    /// Everything in front of the transcript, in one priority-ordered stack.
    ///
    /// Approval and overlay were separate `Option` fields with the precedence
    /// between them spelled out once in the renderer and again in the key
    /// router — in opposite orders. See `ui::modal`.
    modals: ModalStack,
    pending_model_switch: Option<ModelSwitchIntent>,
    layout: UiLayout,
    /// The workspace every tool call in this session resolves against, stamped
    /// onto each activity call so its row can drop the shared prefix.
    statusline: StatusLineConfig,
    statusline_draft: Option<StatusLineConfig>,
    context_limit: u32,
    tick: usize,
    /// Turn-relative tick at which the current reasoning window opened. It is
    /// separate from `tick` because a provider may connect and run tools for a
    /// long time before emitting the first reasoning chunk.
    reasoning_started_tick: Option<usize>,
    /// Turn-relative tick when the most recent nonempty provider stream chunk
    /// arrived. A completed tool must not refresh this: after tool work
    /// settles, the state band needs to distinguish a fresh model update from
    /// a quiet wait for the model's next event.
    model_updated_tick: Option<usize>,
    busy: BusyState,
    /// Deadline for the interactive TUI's double-Ctrl-C exit confirmation.
    /// Kept in the model because every presentation, including fullscreen
    /// overlays and approval prompts, must render the same transient hint.
    exit_confirmation_deadline: Option<std::time::Instant>,
    /// Open slash-command palette. The invariant "open iff input starts with
    /// `/`" is maintained centrally by `refresh_palette` (called from
    /// `push_char`/`pop_char`) plus explicit dismissal in `submit_input`.
    palette: Option<PaletteState>,
    command_error: Option<CommandParseError>,
    /// Why this session cannot answer a prompt yet, if it cannot.
    ///
    /// Set at bootstrap from what the provider registry found, and cleared the
    /// moment the missing half arrives — a provider through `/provider add`,
    /// a model through `/model`.
    prompt_block: Option<PromptBlock>,
    /// Recall of finished submissions for Up/Down browsing. Starts empty every
    /// session; see `PromptHistory`.
    prompt_history: PromptHistory,
}

/// What a session is missing before it can answer anything.
///
/// Two states rather than one flag because they have different remedies, and
/// the message that names the wrong one is worse than no message: a user with
/// a working provider and no selected model does not need to add a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptBlock {
    /// Nothing is registered: no provider, or none that could be built.
    NoProvider,
    /// Providers are registered and the active selection names none of them.
    NoModel,
}

impl PromptBlock {
    /// What the transcript says when a prompt is refused in this state.
    pub(crate) fn refusal(self) -> &'static str {
        match self {
            Self::NoProvider => ONBOARDING_PROMPT_REFUSED,
            Self::NoModel => MODEL_PROMPT_REFUSED,
        }
    }
}

/// Shown when a prompt is submitted while unconfigured. It says the message
/// was not sent: the composer keeps the text, and a prompt that merely
/// produced nothing reads as a dropped keystroke.
pub(crate) const ONBOARDING_PROMPT_REFUSED: &str =
    "Not sent — no model provider is configured yet. Run /provider add to set one up.";

/// Shown when a prompt is submitted in that state.
pub(crate) const MODEL_PROMPT_REFUSED: &str =
    "Not sent — no model is selected. Run /model to pick one.";

pub(crate) const IMPLEMENTATION_HANDOFF_INSTRUCTION: &str = "Implement the approved plan from the preceding plan response. Use the available build tools, make the changes, and carry the work through verification.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentSwitchIntent {
    pub(crate) name: String,
    pub(crate) persist: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelSwitchIntent {
    pub(crate) id: String,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    pub(crate) persist: bool,
}

impl Default for Screen {
    fn default() -> Self {
        Self::new()
    }
}

/// The wall clock, in Unix seconds, in the same domain the model cache stamps
/// its provider timestamps in. A clock before the epoch is not representable
/// as an age, so it reads as zero rather than panicking on the conversion.
pub(crate) fn wall_clock_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Reduce one report to the facts the picker renders.
///
/// Every provider in the cache gets an entry, not only the ones this refresh
/// touched: a picker tab for a provider that was skipped as fresh, or that has
/// never been enumerated, still has to say something truthful about its age,
/// and it can only do that from a timestamp it was given.
fn refresh_snapshot(report: &RefreshReport) -> RefreshSnapshot {
    let mut providers = report
        .cache
        .providers
        .keys()
        .chain(report.cache.provider_checked_at.keys())
        .map(|provider| {
            (
                provider.clone(),
                ProviderFreshness::new(report.cache.provider_checked_at.get(provider).copied()),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut added = BTreeSet::new();
    let mut updated = BTreeSet::new();
    let mut removed = 0;
    let mut rejected = 0;
    for outcome in &report.outcomes {
        let freshness = providers
            .entry(outcome.provider.clone())
            .or_insert_with(|| {
                ProviderFreshness::new(
                    report
                        .cache
                        .provider_checked_at
                        .get(&outcome.provider)
                        .copied(),
                )
            })
            .clone();
        let freshness = match &outcome.status {
            ProviderRefreshStatus::Updated(summary) => {
                added.extend(summary.added.iter().cloned());
                updated.extend(summary.updated.iter().cloned());
                removed += summary.removed.len();
                rejected += summary.rejected;
                freshness
            }
            ProviderRefreshStatus::Failed {
                reason,
                cached_models,
                ..
            } => freshness.failed(reason.clone(), *cached_models),
            // A supersession is not a failure the user can act on: a newer
            // request for the same provider is already in flight, and its
            // outcome is what the picker will report.
            ProviderRefreshStatus::Superseded { .. }
            | ProviderRefreshStatus::SkippedFresh
            | ProviderRefreshStatus::SkippedDisabled
            | ProviderRefreshStatus::RetryCoolingDown => freshness,
        };
        providers.insert(outcome.provider.clone(), freshness);
    }
    RefreshSnapshot::new(providers, added, updated, removed, rejected)
}

impl Screen {
    /// Advance the animation clock to an observed tick (also used by profilers).
    pub fn set_tick(&mut self, tick: usize) {
        self.tick = tick;
    }
    pub fn set_input_tokens(&mut self, tokens: u64) {
        self.input_tokens = tokens;
    }
    #[cfg(test)]
    pub fn set_output_tokens(&mut self, tokens: u64) {
        self.output_tokens = tokens;
    }
    #[cfg(test)]
    pub fn set_context_tokens(&mut self, tokens: u64) {
        self.context_tokens = tokens;
    }

    pub fn context_tokens(&self) -> u64 {
        self.context_tokens
    }
    pub fn input_tokens(&self) -> u64 {
        self.input_tokens
    }
    pub fn output_tokens(&self) -> u64 {
        self.output_tokens
    }
    pub fn agent(&self) -> &str {
        &self.agent
    }
    pub fn model(&self) -> &str {
        &self.model
    }
    pub fn layout(&self) -> UiLayout {
        self.layout
    }
    pub fn statusline(&self) -> StatusLineConfig {
        self.statusline
    }
    pub fn context_limit(&self) -> u32 {
        self.context_limit
    }
    pub fn tick_count(&self) -> usize {
        self.tick
    }
    pub fn set_agent(&mut self, name: String) {
        self.agent = name;
    }
    pub fn set_statusline(&mut self, config: StatusLineConfig) {
        self.statusline = config;
    }

    pub fn new() -> Self {
        Self {
            transcript: Transcript::default(),
            context_tokens: 0,
            input: String::new(),
            pending_steers: Vec::new(),
            steer_notice: None,
            restored_steer_prefix_bytes: 0,
            input_tokens: 0,
            output_tokens: 0,
            agent: "build".to_string(),
            queued_agent: None,
            agent_choices: Vec::new(),
            provider_choices: Vec::new(),
            pending_agent_switch: None,
            queued_agent_persist: None,
            pending_plan_handoff: None,
            task_list: None,
            task_list_clear_pending: false,
            model: String::new(),
            reasoning_effort: None,
            auto_approve: false,
            model_choices: Vec::new(),
            model_provider_names: Vec::new(),
            model_refresh_enabled: true,
            model_refreshing: false,
            model_refresh: RefreshSnapshot::default(),
            now_unix: wall_clock_unix(),
            model_no_longer_listed: false,
            session_id: String::new(),
            modals: ModalStack::default(),
            pending_model_switch: None,
            layout: UiLayout::Transcript,
            statusline: StatusLineConfig::default(),
            statusline_draft: None,
            context_limit: DEFAULT_CONTEXT_LIMIT,
            tick: 0,
            reasoning_started_tick: None,
            model_updated_tick: None,
            busy: BusyState::Idle,
            exit_confirmation_deadline: None,
            palette: None,
            command_error: None,
            prompt_block: None,
            prompt_history: PromptHistory::default(),
        }
    }

    /// Start the session in the unconfigured state: say so in the transcript,
    /// and open the provider form so the first run's answer is one keystroke
    /// away rather than a command the user has to know about.
    ///
    /// Called at bootstrap, after `start_session` — the notice is a session
    /// update, which only cements below a session header.
    pub fn begin_provider_onboarding(&mut self) {
        self.prompt_block = Some(PromptBlock::NoProvider);
        self.open_provider_setup();
    }

    /// Providers work but nothing is selected: refuse prompts and open the
    /// model picker, which is the remedy in the same way the provider form is
    /// the remedy for having no provider at all.
    pub fn begin_model_selection(&mut self) {
        self.prompt_block = Some(PromptBlock::NoModel);
        self.open_model_picker();
    }

    /// Cement a bootstrap-time line under the session header. Public because
    /// what the provider registry found is decided in `runtime/`, which owns
    /// the config, and reported here, which owns the transcript.
    pub fn note_session(&mut self, message: &str) {
        self.cement_session_update(message.to_string());
    }

    /// Record what a refresh established, and narrate it only if it was asked
    /// for.
    ///
    /// The facts always land: the picker dates its catalog from them and marks
    /// the providers that failed. The *transcript* is reserved for refreshes
    /// the user initiated, because a startup sweep touches every configured
    /// provider — including ones this session will never use — and an
    /// unreachable placeholder endpoint would open every launch with an error
    /// nobody asked about. `RefreshReason::is_explicit` already draws that
    /// line: a picker-open sweep also stays quiet, since its result is on
    /// screen in the picker that triggered it.
    pub fn note_model_refresh(&mut self, report: &RefreshReport) {
        self.model_refreshing = false;
        self.model_refresh = refresh_snapshot(report);
        if let Some(picker) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::model_picker_mut)
        {
            picker.set_refreshing(false);
            picker.set_refresh(self.model_refresh.clone());
        }
        if !report.reason.is_explicit() {
            return;
        }
        for outcome in &report.outcomes {
            let message = match &outcome.status {
                ProviderRefreshStatus::Updated(summary) => format!(
                    "{}: Updated just now · {} added, {} changed, {} removed{}",
                    outcome.provider,
                    summary.added.len(),
                    summary.updated.len(),
                    summary.removed.len(),
                    if summary.rejected == 0 {
                        String::new()
                    } else {
                        format!(", {} rejected", summary.rejected)
                    }
                ),
                ProviderRefreshStatus::Failed {
                    reason,
                    cached_models,
                    ..
                } => format!(
                    "{}: refresh failed: {reason}{}",
                    outcome.provider,
                    if *cached_models == 0 {
                        "; no cached models remain".to_string()
                    } else {
                        format!("; {cached_models} cached models remain available")
                    }
                ),
                ProviderRefreshStatus::Superseded { .. } => format!(
                    "{}: refresh superseded by a newer request",
                    outcome.provider
                ),
                ProviderRefreshStatus::SkippedFresh
                | ProviderRefreshStatus::SkippedDisabled
                | ProviderRefreshStatus::RetryCoolingDown => continue,
            };
            self.cement_session_update(message);
            for issue in &outcome.issues {
                self.cement_session_update(format!("{}: {issue}", outcome.provider));
            }
        }
        if let pluto_engine::models::CacheWriteStatus::SessionOnly(reason) = &report.cache_write {
            self.cement_session_update(format!(
                "Model catalog updated for this session; could not save: {reason}"
            ));
        }
        if let pluto_engine::models::MetadataStatus::Degraded(reason) = &report.metadata {
            self.cement_session_update(format!("Model metadata enrichment degraded: {reason}"));
        }
    }

    /// Render `/diff`: turn the engine's per-path outcomes into cemented
    /// blocks. A changed path becomes a themed, collapsible mutation block
    /// (reusing the synthetic `diff` tool name so `toolview` renders the real
    /// colored rows); no changes becomes a muted notice; and a lone `NotTracked`
    /// becomes the corresponding muted notice rather than an empty view.
    pub fn cement_session_diff(&mut self, outcomes: Vec<DiffOutcome>) {
        if outcomes.is_empty() {
            self.transcript.cement(LiveContent::Notice(
                "No workspace changes this session.".to_string(),
            ));
            return;
        }
        if outcomes.len() == 1 {
            match &outcomes[0] {
                DiffOutcome::Error { path, error, .. } if *error == DiffError::NotTracked => {
                    self.transcript.cement(LiveContent::Notice(format!(
                        "No changes for {} in this session",
                        path,
                    )));
                    return;
                }
                _ => {}
            }
        }
        for outcome in outcomes {
            match outcome {
                DiffOutcome::Rendered {
                    path,
                    operation,
                    diff,
                } => {
                    let report = serde_json::json!({
                        "operation": operation.report_operation(),
                        "path": path.clone(),
                        "lines_added": diff.lines_added,
                        "lines_removed": diff.lines_removed,
                        "diff": diff.text,
                        "diff_truncated": diff.truncated,
                    })
                    .to_string();
                    self.transcript.cement(LiveContent::ToolComplete {
                        name: "diff".to_string(),
                        args: path.clone(),
                        output: report,
                        status: ToolStatus::Ok,
                    });
                }
                DiffOutcome::Error { path, error } => {
                    self.transcript.cement(LiveContent::ToolComplete {
                        name: "diff".to_string(),
                        args: path.clone(),
                        output: format!("{}: {error}", path),
                        status: ToolStatus::Err,
                    });
                }
            }
        }
    }

    /// A provider was configured mid-session and the registry now has
    /// something in it: accept prompts again, and put the model picker in
    /// front of the user.
    ///
    /// The picker rather than an automatic choice: `/provider add` writes
    /// `model = ""` and no `default_model`, so a freshly synced provider has
    /// hundreds of models and no selected one. Choosing through the picker
    /// runs the ordinary `/model` path, which announces and persists the
    /// selection exactly as a manual switch does.
    pub fn finish_provider_onboarding(&mut self) {
        // Straight from one block to the next: the provider is usable and
        // nothing is selected yet, so the picker follows the form.
        match self.model.is_empty() {
            true => self.begin_model_selection(),
            false => self.prompt_block = None,
        }
    }

    /// Why a prompt cannot be answered yet, if it cannot.
    pub(crate) fn prompt_block(&self) -> Option<PromptBlock> {
        self.prompt_block
    }

    /// Answer a prompt that has nowhere to go. The composer keeps its text, so
    /// repeated Enter is possible; the notice is not repeated, because saying
    /// the same sentence three times is noise, not emphasis.
    pub(crate) fn refuse_blocked_prompt(&mut self, block: PromptBlock) {
        let refusal = block.refusal();
        let already_said =
            self.transcript()
                .cemented()
                .last()
                .is_some_and(|item| match &item.content {
                    LiveContent::SessionUpdate(message) => message == refusal,
                    _ => false,
                });
        if already_said {
            return;
        }
        self.cement_session_update(refusal.to_string());
    }

    pub fn pending_approval(&self) -> Option<&str> {
        self.modals.approval().map(ApprovalState::request_id)
    }

    pub fn approval(&self) -> Option<&ApprovalState> {
        self.modals.approval()
    }

    pub fn clear_pending_approval(&mut self) {
        self.modals.close_approval();
        self.transcript.replace_live(LiveContent::Empty);
    }

    pub(crate) fn move_approval(&mut self, delta: isize) {
        let Some(approval) = self.modals.approval_mut() else {
            return;
        };
        approval.selected = (approval.selected as isize + delta)
            .rem_euclid(ApprovalAction::COUNT as isize) as usize;
    }

    pub(crate) fn select_approval(&mut self, index: usize) -> bool {
        let Some(action) = ApprovalAction::from_index(index) else {
            return false;
        };
        let Some(approval) = self.modals.approval_mut() else {
            return false;
        };
        approval.selected = action.index();
        true
    }

    pub(crate) fn confirm_approval(&mut self) -> Option<ApprovalResolution> {
        let approval = self.modals.take_approval()?;
        let action = approval.selected_action();
        let decision = match action {
            ApprovalAction::AllowOnce => ApprovalDecision::AllowOnce,
            ApprovalAction::Reject | ApprovalAction::RejectWithFeedback => {
                self.transcript
                    .replace_live(rejected_approval(&approval.calls));
                ApprovalDecision::Deny
            }
            ApprovalAction::AllowSession => ApprovalDecision::AllowSession,
            ApprovalAction::AllowWorkspace => ApprovalDecision::AllowWorkspace,
        };
        if matches!(
            action,
            ApprovalAction::AllowOnce
                | ApprovalAction::AllowSession
                | ApprovalAction::AllowWorkspace
        ) {
            self.transcript.replace_live(LiveContent::Empty);
        }
        Some(ApprovalResolution {
            request_id: approval.request_id,
            decision,
        })
    }

    /// Set the context meter's denominator, resolved at bootstrap from config
    /// or from what the provider reports. A bootstrap-time write like
    /// `apply_config`, never a reducer transition. Zero is ignored: a meter
    /// divided by nothing reports every session as full.
    pub fn set_context_limit(&mut self, tokens: u32) {
        if tokens > 0 {
            self.context_limit = tokens;
        }
    }

    pub fn set_auto_approve(&mut self, enabled: bool) {
        self.auto_approve = enabled;
    }

    /// Terminal scrollback, oldest first.
    ///
    /// Handed out as a slice, never as `&mut Vec`: cement is append-only and
    /// written to the terminal once, so the only legal mutation is the one
    /// `cement_live` performs. A caller holding `&mut Vec` could truncate or
    /// revise a row the terminal has already emitted, which is precisely the
    /// invariant `ui::repaint_invariants` sweeps for.
    pub(crate) fn cemented(&self) -> &[CementedItem] {
        self.transcript.cemented()
    }

    /// The in-progress region: what the model is currently producing.
    pub fn live(&self) -> &LiveContent {
        self.transcript.live()
    }

    /// How much of each tool call the transcript renders.
    pub fn activity_detail(&self) -> ActivityDetail {
        self.transcript.activity_detail()
    }

    /// Resolved render policy. It is copied so views never hold a borrow of
    /// `Screen` merely to inspect an experiment gate.
    /// Elapsed time in the current turn, derived from deterministic repaint
    /// ticks rather than a wall clock. A starved tick task under-reports this
    /// hint, which is acceptable because it is not used for billing or control.
    pub(crate) fn elapsed_for_tick(tick: usize) -> Duration {
        TICK_INTERVAL.saturating_mul(u32::try_from(tick).unwrap_or(u32::MAX))
    }

    pub fn turn_elapsed(&self) -> Duration {
        Self::elapsed_for_tick(self.tick)
    }

    /// Elapsed time for the live item currently rendered. Connecting and
    /// streaming use the whole turn; a reasoning window starts its own clock
    /// when the first reasoning chunk transitions the transcript into it.
    pub(crate) fn live_elapsed(&self) -> Duration {
        match self.live() {
            LiveContent::Reasoning(_) => self.reasoning_elapsed(),
            LiveContent::Activity(activity) if activity.has_reasoning() => self.reasoning_elapsed(),
            _ => self.turn_elapsed(),
        }
    }

    /// Time since the latest provider stream update in the active turn.
    ///
    /// The timestamp belongs to `Screen`, where provider events arrive. Views
    /// use it to describe freshness but never infer provider activity from a
    /// repaint or from a tool result.
    pub(crate) fn model_update_age(&self) -> Option<Duration> {
        self.model_updated_tick
            .map(|updated| Self::elapsed_for_tick(self.tick.saturating_sub(updated)))
    }

    fn reasoning_elapsed(&self) -> Duration {
        let start = self.reasoning_started_tick.unwrap_or(self.tick);
        Self::elapsed_for_tick(self.tick.saturating_sub(start))
    }

    /// The provider/model pair for a newly-started turn. The state band needs
    /// this even when phased live rendering is off, so it stays a screen-level
    /// presentation fact rather than being inferred from a renderer-specific
    /// spinner payload.
    pub(crate) fn spinner_detail(&self) -> SpinnerDetail {
        if let Some(choice) = self
            .model_choices
            .iter()
            .find(|choice| choice.id == self.model)
        {
            return SpinnerDetail {
                provider: choice.provider.clone(),
                model: choice.display_name.clone(),
            };
        }

        let (provider, model) = self
            .model
            .split_once('/')
            .map_or(("provider", self.model.as_str()), |(provider, model)| {
                (provider, model)
            });
        SpinnerDetail {
            provider: provider.to_string(),
            model: model.to_string(),
        }
    }

    /// The transcript, for readers that want the region itself rather than one
    /// of the four accessors above.
    ///
    /// Read-only on purpose: every mutation of the transcript is a named
    /// operation on `Screen`, because each one also has a turn-state or modal
    /// consequence that `Screen` — not the transcript — is responsible for
    /// sequencing.
    pub(crate) fn transcript(&self) -> &Transcript {
        &self.transcript
    }

    pub(crate) fn task_list(&self) -> Option<&TaskListState> {
        self.task_list.as_ref()
    }

    fn cement_task_list(&mut self) {
        let Some(state) = self.task_list.as_mut() else {
            return;
        };
        if !state.mark_cemented() {
            return;
        }
        let output = match serde_json::to_string(state.report()) {
            Ok(output) => output,
            Err(error) => {
                tracing::warn!(%error, "could not serialize task list for transcript");
                return;
            }
        };
        self.transcript.cement(LiveContent::ToolComplete {
            name: "update_plan".to_string(),
            args: String::new(),
            output,
            status: ToolStatus::Ok,
        });
    }

    pub(crate) fn cement_task_list_on_exit(&mut self) {
        self.cement_task_list();
    }

    fn accept_task_list(&mut self, report: PlanReport) {
        if report.items.is_empty() {
            self.task_list_clear_pending = true;
            return;
        }
        self.task_list_clear_pending = false;
        self.task_list = Some(TaskListState::new(report));
    }

    fn settle_task_list_if_ready(&mut self) {
        if self.live_tool_count() > 0 {
            return;
        }
        if self.task_list_clear_pending {
            self.cement_task_list();
            self.task_list = None;
            self.task_list_clear_pending = false;
            return;
        }
        if self
            .task_list
            .as_ref()
            .is_some_and(TaskListState::is_complete)
        {
            self.cement_task_list();
        }
    }

    /// Test-only mutable access, for setup that would otherwise have to drive a
    /// whole turn to reach the state under test.
    #[cfg(test)]
    pub(crate) fn transcript_mut(&mut self) -> &mut Transcript {
        &mut self.transcript
    }

    /// Settle the live region into cement. See `Transcript::cement_live`.
    pub fn cement_live(&mut self) {
        self.transcript.cement_live();
    }

    /// Cement only the completed prefix of the live region.
    pub(crate) fn cement_live_prefix(&mut self) {
        self.transcript.cement_live_prefix();
    }

    /// Drop every cemented item and reset the live region.
    pub(crate) fn clear_transcript(&mut self) {
        self.transcript.clear_transcript();
    }

    /// Give the most recent clipped item an expansion companion.
    pub(crate) fn expand_latest(&mut self) -> bool {
        self.transcript.expand_latest()
    }

    /// Give the nth expandable item an expansion companion.
    pub(crate) fn expand_tool(&mut self, ordinal: usize) -> bool {
        self.transcript.expand_tool(ordinal)
    }

    /// Change how much of each tool call is rendered, cementing the open
    /// activity segment first so the change applies from here on.
    pub fn set_activity_detail(&mut self, detail: ActivityDetail) -> bool {
        self.transcript.set_activity_detail(detail)
    }

    /// Tool calls dispatched and not yet resolved, in dispatch order.
    /// The live rail's rows: dispatched calls and settled-but-held results.
    pub(crate) fn live_tool_rows(&self) -> Vec<LiveToolRow> {
        self.transcript.live_tool_rows()
    }

    /// Number of tool calls represented by the live tool presentation.
    pub(crate) fn live_tool_count(&self) -> usize {
        self.transcript.live_tool_count()
    }

    pub(crate) fn running(&self) -> &[RunningTool] {
        self.transcript.running()
    }

    /// Record the workspace every subsequent tool call resolves against.
    /// Stamped onto each call rather than read at render time: a restored
    /// session's rows belong to the workspace they were made in, which need
    /// not be the one running now.
    pub fn set_workspace_root(&mut self, root: impl Into<std::path::PathBuf>) {
        self.transcript.set_workspace_root(root.into());
    }

    /// Toggle automatic host approval from the interactive `/yolo` command.
    ///
    /// This is a session preference, so record the transition in the durable
    /// session-update stream rather than leaving only the status indicator to
    /// explain why approval prompts changed.
    pub(crate) fn toggle_auto_approve(&mut self) -> bool {
        let enabled = !self.auto_approve;
        self.auto_approve = enabled;
        self.cement_session_update(format!(
            "Automatic approvals {}",
            if enabled { "enabled" } else { "disabled" }
        ));
        enabled
    }

    /// Rebuild a transcript from stored messages, newest `limit` blocks kept.
    ///
    /// Only the tail is replayed. The model still receives the whole history —
    /// that is `load_history`'s job — but pushing thousands of rows into
    /// terminal scrollback at launch would bury the prompt the session is
    /// resuming at. Visual replay and model context are deliberately different
    /// lengths.
    ///
    /// A tool result is stored apart from the call that produced it, so the
    /// name and arguments are recovered by matching `tool_call_id` against the
    /// `tool_calls` of the assistant messages seen so far.
    pub fn restore(&mut self, messages: &[StoredMessage], limit: usize) {
        let entries = messages
            .iter()
            .cloned()
            .map(HistoryEntry::Message)
            .collect::<Vec<_>>();
        self.restore_entries(&entries, limit);
    }

    pub fn restore_entries(&mut self, entries: &[HistoryEntry], limit: usize) {
        if self.transcript.activity_detail() == ActivityDetail::Compact {
            self.restore_compact_entries(entries, limit);
            return;
        }
        let mut dispatched: HashMap<&str, (&str, &str)> = HashMap::new();
        let mut blocks = Vec::new();
        let mut activity = ActivityState::new();
        for entry in entries {
            let message = match entry {
                HistoryEntry::Message(message) => message,
                HistoryEntry::ToolCancelled {
                    tool_call_id,
                    cause,
                } => {
                    let (name, args) = dispatched
                        .get(tool_call_id.as_str())
                        .copied()
                        .unwrap_or(("tool", ""));
                    blocks.push(LiveContent::ToolComplete {
                        name: name.to_string(),
                        args: args.to_string(),
                        output: cause.tool_result().to_string(),
                        status: ToolStatus::Cancelled,
                    });
                    continue;
                }
                HistoryEntry::TurnInterrupted { cause } => {
                    blocks.push(LiveContent::Notice(match cause {
                        pluto_engine::history::InterruptionCause::UserCancellation => {
                            "Interrupted by user".to_string()
                        }
                        pluto_engine::history::InterruptionCause::ProcessEnded => {
                            "Interrupted because Pluto exited".to_string()
                        }
                        // Restored from history, so the usage numbers the live
                        // notice carried are gone. The dimension is what a
                        // reader of an old transcript needs anyway.
                        pluto_engine::history::InterruptionCause::BudgetExhausted(kind) => {
                            format!("Stopped: reached the {} limit", kind.label())
                        }
                    }));
                    continue;
                }
                HistoryEntry::AgentTransition { transition } => {
                    blocks.push(LiveContent::Notice(Self::format_agent_transition(
                        transition,
                    )));
                    continue;
                }
            };
            for call in &message.tool_calls {
                dispatched.insert(call.id.as_str(), (&call.name, &call.args));
            }
            if matches!(message.role, Role::Assistant)
                && let Some(reasoning) = message.reasoning.as_deref()
                && !reasoning.trim().is_empty()
            {
                blocks.push(LiveContent::Reasoning(reasoning.into()));
            }
            let content = match message.role {
                Role::User => LiveContent::Echo(message.content.clone()),
                Role::Assistant if !message.content.trim().is_empty() => {
                    LiveContent::Markdown(message.content.clone())
                }
                // An assistant turn that only issued tool calls has no text of
                // its own; its calls surface as the results below.
                Role::Assistant => continue,
                Role::Tool => {
                    let (name, args) = message
                        .tool_call_id
                        .as_deref()
                        .and_then(|id| dispatched.get(id).copied())
                        .unwrap_or(("tool", ""));
                    if self.transcript.activity_detail() == ActivityDetail::Compact {
                        activity.calls.push(ActivityCall {
                            id: message.tool_call_id.clone().unwrap_or_default(),
                            name: name.to_string(),
                            args: args.to_string(),
                            output: message.content.clone(),
                            status: message.tool_status.map(|status| match status {
                                ToolOutcome::Ok => ToolStatus::Ok,
                                ToolOutcome::Err => ToolStatus::Err,
                                ToolOutcome::Cancelled => ToolStatus::Cancelled,
                            }),
                            workspace_root: self.transcript.workspace_root(),
                        });
                        continue;
                    }
                    LiveContent::ToolComplete {
                        name: name.to_string(),
                        args: args.to_string(),
                        output: message.content.clone(),
                        status: ToolStatus::Ok,
                    }
                }
                Role::System => continue,
            };
            blocks.push(content);
        }
        if self.transcript.activity_detail() == ActivityDetail::Compact && activity.has_content() {
            blocks.push(LiveContent::ActivityReceipt(activity));
        }
        for content in blocks
            .into_iter()
            .rev()
            .take(limit)
            .rev()
            .collect::<Vec<_>>()
        {
            self.transcript.cement(content);
        }
    }

    fn restore_compact_entries(&mut self, entries: &[HistoryEntry], limit: usize) {
        let mut dispatched: HashMap<&str, (&str, &str)> = HashMap::new();
        let mut activity = ActivityState::new();
        let mut blocks = Vec::new();
        let flush = |activity: &mut ActivityState, blocks: &mut Vec<LiveContent>| {
            if activity.has_content() {
                blocks.push(LiveContent::ActivityReceipt(std::mem::replace(
                    activity,
                    ActivityState::new(),
                )));
            }
        };
        for entry in entries {
            match entry {
                HistoryEntry::Message(message) => {
                    for call in &message.tool_calls {
                        dispatched.insert(call.id.as_str(), (&call.name, &call.args));
                    }
                    if message.role == Role::Assistant {
                        if let Some(reasoning) = message.reasoning.as_deref() {
                            activity.push_reasoning(reasoning);
                        }
                        if !message.content.trim().is_empty() {
                            flush(&mut activity, &mut blocks);
                            blocks.push(LiveContent::Markdown(message.content.clone()));
                        }
                    } else if message.role == Role::User {
                        flush(&mut activity, &mut blocks);
                        blocks.push(LiveContent::Echo(message.content.clone()));
                    } else if message.role == Role::Tool {
                        let (name, args) = message
                            .tool_call_id
                            .as_deref()
                            .and_then(|id| dispatched.get(id).copied())
                            .unwrap_or(("tool", ""));
                        activity.calls.push(ActivityCall {
                            id: message.tool_call_id.clone().unwrap_or_default(),
                            name: name.to_string(),
                            args: args.to_string(),
                            output: message.content.clone(),
                            status: message.tool_status.map(|status| match status {
                                ToolOutcome::Ok => ToolStatus::Ok,
                                ToolOutcome::Err => ToolStatus::Err,
                                ToolOutcome::Cancelled => ToolStatus::Cancelled,
                            }),
                            workspace_root: self.transcript.workspace_root(),
                        });
                    }
                }
                HistoryEntry::ToolCancelled {
                    tool_call_id,
                    cause,
                } => {
                    let (name, args) = dispatched
                        .get(tool_call_id.as_str())
                        .copied()
                        .unwrap_or(("tool", ""));
                    activity.calls.push(ActivityCall {
                        id: tool_call_id.as_str().to_string(),
                        name: name.to_string(),
                        args: args.to_string(),
                        output: cause.tool_result().to_string(),
                        status: Some(ToolStatus::Cancelled),
                        workspace_root: self.transcript.workspace_root(),
                    });
                }
                HistoryEntry::TurnInterrupted { cause } => {
                    flush(&mut activity, &mut blocks);
                    blocks.push(LiveContent::Notice(match cause {
                        pluto_engine::history::InterruptionCause::UserCancellation => {
                            "Interrupted by user".to_string()
                        }
                        pluto_engine::history::InterruptionCause::ProcessEnded => {
                            "Interrupted because Pluto exited".to_string()
                        }
                        // Restored from history, so the usage numbers the live
                        // notice carried are gone. The dimension is what a
                        // reader of an old transcript needs anyway.
                        pluto_engine::history::InterruptionCause::BudgetExhausted(kind) => {
                            format!("Stopped: reached the {} limit", kind.label())
                        }
                    }));
                }
                HistoryEntry::AgentTransition { transition } => {
                    flush(&mut activity, &mut blocks);
                    blocks.push(LiveContent::Notice(Self::format_agent_transition(
                        transition,
                    )));
                }
            }
        }
        flush(&mut activity, &mut blocks);
        for content in blocks.into_iter().rev().take(limit).rev() {
            self.transcript.cement(content);
        }
    }

    fn format_agent_transition(transition: &pluto_engine::agent::AgentTransition) -> String {
        fn tools(tools: &[String]) -> String {
            if tools.is_empty() {
                "(none)".to_string()
            } else {
                tools.join(", ")
            }
        }
        format!(
            "Agent changed from {} (tools: {}) to {} (tools: {})",
            transition.before.agent,
            tools(&transition.before.tools),
            transition.after.agent,
            tools(&transition.after.tools),
        )
    }

    #[cfg(test)]
    pub fn push_char(&mut self, c: char) {
        let registry = test_registry();
        self.push_char_with_registry(c, &registry);
    }

    pub fn push_char_with_registry(&mut self, c: char, registry: &CommandRegistry) {
        self.input.push(c);
        self.refresh_palette(registry);
    }

    #[cfg(test)]
    pub fn pop_char(&mut self) {
        let registry = test_registry();
        self.pop_char_with_registry(&registry);
    }

    pub fn pop_char_with_registry(&mut self, registry: &CommandRegistry) {
        self.input.pop();
        self.refresh_palette(registry);
    }

    /// Replace the whole input buffer and reconcile the palette state. Central
    /// entry point for completing a command or injecting text (paste/controller).
    #[cfg(test)]
    pub fn set_input(&mut self, input: impl Into<String>) {
        let registry = test_registry();
        self.set_input_with_registry(input, &registry);
    }

    pub fn set_input_with_registry(
        &mut self,
        input: impl Into<String>,
        registry: &CommandRegistry,
    ) {
        self.input = input.into();
        self.refresh_palette(registry);
    }

    /// Up at the idle composer: recall the previous submitted prompt. The first
    /// press saves the live draft; repeated presses walk toward the oldest
    /// entry, clamped so the walk never falls off the top. Routing through
    /// `set_input_with_registry` keeps the "palette open iff input starts with
    /// `/`" invariant even when a recalled entry is a slash command.
    pub(crate) fn history_previous_with_registry(&mut self, registry: &CommandRegistry) {
        if self.prompt_history.entries.is_empty() {
            return;
        }
        match self.prompt_history.position {
            None => {
                self.prompt_history.draft = self.input.clone();
                self.prompt_history.position = Some(self.prompt_history.entries.len() - 1);
            }
            Some(position) => {
                self.prompt_history.position = Some(position.saturating_sub(1));
            }
        }
        let Some(position) = self.prompt_history.position else {
            return;
        };
        let Some(entry) = self.prompt_history.entries.get(position).cloned() else {
            self.prompt_history.reset_browsing();
            return;
        };
        self.set_input_with_registry(entry, registry);
    }

    /// Down from a recalled entry: walk toward the newest. Past the newest, the
    /// saved draft is restored and browsing ends; on a live composer (nothing
    /// was recalled) Down is a no-op, so multi-row cursor movement is
    /// unaffected.
    pub(crate) fn history_next_with_registry(&mut self, registry: &CommandRegistry) {
        let Some(position) = self.prompt_history.position else {
            return;
        };
        let next = position.saturating_add(1);
        if next >= self.prompt_history.entries.len() {
            let draft = std::mem::take(&mut self.prompt_history.draft);
            self.prompt_history.position = None;
            self.set_input_with_registry(draft, registry);
        } else {
            self.prompt_history.position = Some(next);
            let entry = self.prompt_history.entries[next].clone();
            self.set_input_with_registry(entry, registry);
        }
    }

    /// The raw input buffer.
    pub fn input_chars(&self) -> &str {
        &self.input
    }

    /// Clear the input and close any open palette (used after executing or
    /// completing a slash command). Keeps the "palette open iff input starts
    /// with `/`" invariant.
    pub fn clear_input_and_dismiss(&mut self) {
        self.prompt_history.reset_browsing();
        self.input.clear();
        self.palette = None;
        self.command_error = None;
    }

    /// Open palette state. Returns `None` when the palette is closed.
    pub fn palette(&self) -> Option<PaletteState> {
        self.palette.clone()
    }

    pub(crate) fn palette_visible(&self) -> bool {
        self.palette
            .as_ref()
            .is_some_and(|palette| !palette.dismissed)
    }

    pub(crate) fn arm_exit_confirmation(&mut self, deadline: std::time::Instant) {
        self.exit_confirmation_deadline = Some(deadline);
    }

    pub(crate) fn exit_confirmation_active(&self, now: std::time::Instant) -> bool {
        self.exit_confirmation_deadline
            .is_some_and(|deadline| now < deadline)
    }

    pub(crate) fn exit_confirmation_visible(&self) -> bool {
        self.exit_confirmation_deadline.is_some()
    }

    pub(crate) fn clear_exit_confirmation(&mut self) -> bool {
        self.exit_confirmation_deadline.take().is_some()
    }

    pub(crate) fn expire_exit_confirmation(&mut self, now: std::time::Instant) -> bool {
        if self
            .exit_confirmation_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            return self.clear_exit_confirmation();
        }
        false
    }

    pub fn statusline_editor(&self) -> bool {
        self.palette
            .as_ref()
            .is_some_and(|palette| palette.statusline_editor && !palette.dismissed)
    }
    pub fn statusline_visible(&self, status: StatusLine) -> bool {
        let configured = self
            .statusline_draft
            .unwrap_or(self.statusline)
            .is_visible(status);
        // Hiding the automatic-approval indicator would make a security
        // boundary invisible. It remains rendered while active even when an
        // older persisted statusline preference omitted the new segment.
        configured || (status == StatusLine::Approval && self.auto_approve)
    }
    pub fn statusline_toggle(&mut self) {
        let selected = self.palette.as_ref().map_or(0, |palette| palette.selected);
        let mut draft = self.statusline_draft.unwrap_or(self.statusline);
        let status = draft.at(selected);
        draft.set(status, !draft.is_visible(status));
        self.statusline_draft = Some(draft);
    }
    pub fn statusline_reorder(&mut self, delta: isize) {
        let Some(palette) = self.palette.as_mut() else {
            return;
        };
        let mut draft = self.statusline_draft.unwrap_or(self.statusline);
        draft.move_entry(&mut palette.selected, delta);
        self.statusline_draft = Some(draft);
    }
    pub fn statusline_order(&self) -> impl Iterator<Item = StatusLine> {
        self.statusline_draft.unwrap_or(self.statusline).order()
    }
    pub fn statusline_commit(&mut self) {
        if let Some(draft) = self.statusline_draft.take() {
            self.statusline = draft;
        }
        self.prompt_history.reset_browsing();
        self.palette = None;
        self.input.clear();
    }

    pub fn statusline_cancel(&mut self) {
        self.statusline_draft = None;
        self.prompt_history.reset_browsing();
        self.palette = None;
        self.input.clear();
    }

    pub fn open_statusline_editor(&mut self) {
        self.statusline_draft = Some(self.statusline);
        self.prompt_history.reset_browsing();
        self.input = "/statusline ".to_string();
        self.palette = Some(PaletteState {
            path: CommandPath::root(),
            selected: 0,
            selected_key: None,
            argument_command: None,
            dismissed: false,
            statusline_editor: true,
        });
    }

    /// The currently matching entries at the active group path, or `[]` when
    /// the palette is dismissed or nothing matches. The typed prefix is
    /// matched against root names or submenu leaf slugs.
    #[cfg(test)]
    pub fn palette_candidates(&self) -> Vec<CompletionItem> {
        let registry = test_registry();
        self.palette_candidates_with_registry(&registry)
    }

    pub fn palette_candidates_with_registry(
        &self,
        registry: &CommandRegistry,
    ) -> Vec<CompletionItem> {
        let Some(palette) = self.palette.as_ref() else {
            return Vec::new();
        };
        if palette.dismissed || !self.input.starts_with('/') {
            return Vec::new();
        }
        let prefix = self.palette_prefix();
        palette.argument_command.as_ref().map_or_else(
            || registry.palette_completion(&palette.path, prefix),
            |command| registry.argument_values(command, prefix),
        )
    }

    /// Classify the selected command without importing palette wording into
    /// the state model. The engine's agent-switch queue is the reason `/agent`
    /// is deferred rather than refused while a turn is running; commands that
    /// would discard or replace turn state wait until the turn is over.
    pub(crate) fn command_availability(&self, command: &CommandDescriptor) -> CommandAvailability {
        self.command_id_availability(command.id().as_str())
    }

    /// The agent picker enters through a dedicated overlay rather than a
    /// descriptor row, but it is the same operation as `/agent <name>`. Keep
    /// the classification in one place so the palette and picker cannot
    /// disagree about whether a busy switch queues or refuses.
    pub(crate) fn agent_picker_availability(&self) -> CommandAvailability {
        self.command_id_availability(AGENT_SELECT_COMMAND)
    }

    fn command_id_availability(&self, command_id: &str) -> CommandAvailability {
        // Only the commands that would tear the turn out from under an
        // in-flight cancellation are refused while it finishes. Refusing
        // everything made `/quit`, `/theme`, and `/help` silently no-op —
        // `submit` drops a refused item — which reads as a frozen UI rather
        // than as a deliberate guard.
        let turn_destructive = matches!(
            command_id,
            CLEAR_COMMAND | PROVIDER_ADD_COMMAND | RESUME_COMMAND
        );
        if self.is_cancelling() && turn_destructive {
            return CommandAvailability::Refused(AvailabilityReason::CancellationInProgress);
        }
        if !self.is_busy() {
            return CommandAvailability::Available;
        }
        match command_id {
            AGENT_SELECT_COMMAND => {
                CommandAvailability::Deferred(AvailabilityReason::AgentSwitchWaitsForTurn)
            }
            CLEAR_COMMAND | PROVIDER_ADD_COMMAND | RESUME_COMMAND => {
                CommandAvailability::Refused(AvailabilityReason::TurnInProgress)
            }
            _ => CommandAvailability::Available,
        }
    }

    pub(crate) fn palette_item_availability(
        &self,
        registry: &CommandRegistry,
        item: &CompletionItem,
    ) -> CommandAvailability {
        match item {
            CompletionItem::Command(command) => registry
                .command(command)
                .map_or(CommandAvailability::Available, |descriptor| {
                    self.command_availability(descriptor)
                }),
            CompletionItem::ArgumentValue { command, .. } => registry
                .command(command)
                .map_or(CommandAvailability::Available, |descriptor| {
                    self.command_availability(descriptor)
                }),
            CompletionItem::Group(_) => CommandAvailability::Available,
        }
    }

    pub(crate) fn palette_root_no_match(&self, registry: &CommandRegistry) -> bool {
        self.palette
            .as_ref()
            .is_some_and(|palette| palette.path.is_root() && palette.argument_command.is_none())
            && self.palette_visible()
            && self.palette_candidates_with_registry(registry).is_empty()
    }

    pub(crate) fn palette_prefix(&self) -> &str {
        let text = self.input.strip_prefix('/').unwrap_or_default();
        let path_len = self
            .palette
            .as_ref()
            .map_or(0, |palette| palette.path.segment_count());
        text.split_whitespace().nth(path_len).unwrap_or("")
    }

    /// Move the palette selection up (wrap-around). No-op when closed.
    #[cfg(test)]
    pub fn palette_up(&mut self) {
        let registry = test_registry();
        self.palette_up_with_registry(&registry);
    }

    pub fn palette_up_with_registry(&mut self, registry: &CommandRegistry) {
        self.palette_step(registry, -1);
    }

    /// Move the palette selection down (wrap-around). No-op when closed.
    #[cfg(test)]
    pub fn palette_down(&mut self) {
        let registry = test_registry();
        self.palette_down_with_registry(&registry);
    }

    pub fn palette_down_with_registry(&mut self, registry: &CommandRegistry) {
        self.palette_step(registry, 1);
    }

    /// Move the palette selection by `delta`, wrapping at both ends. No-op when
    /// the palette is closed or nothing matches.
    ///
    /// The current index is read out before the mutable borrow is taken: the
    /// candidate list is derived from `&self`, which is why this was previously
    /// written as an `is_none` check followed by two `expect("guarded above")`
    /// re-assertions of it. Binding the value instead of the palette lets the
    /// borrows stay disjoint without either.
    fn palette_step(&mut self, registry: &CommandRegistry, delta: isize) {
        if self.statusline_editor() {
            self.palette_move(delta);
            return;
        }
        let Some(current) = self.palette.as_ref().map(|palette| palette.selected) else {
            return;
        };
        let candidates = self.palette_candidates_with_registry(registry);
        if candidates.is_empty() {
            return;
        }
        let selected = (current as isize + delta).rem_euclid(candidates.len() as isize) as usize;
        let selected_key = candidates.get(selected).cloned();
        let Some(palette) = self.palette.as_mut() else {
            return;
        };
        palette.selected = selected;
        palette.selected_key = selected_key;
    }

    /// Close the palette. No-op when already closed.
    pub fn palette_dismiss(&mut self) {
        self.statusline_draft = None;
        self.prompt_history.reset_browsing();
        if let Some(palette) = self.palette.as_mut() {
            palette.dismissed = true;
        }
    }

    fn palette_move(&mut self, delta: isize) {
        if let Some(palette) = self.palette.as_mut() {
            palette.selected = (palette.selected as isize + delta)
                .rem_euclid(StatusLine::ALL.len() as isize) as usize;
        }
    }

    /// The currently selected command, if the palette is open and the selection
    /// indexes a candidate.
    pub fn palette_selected_item(&self, registry: &CommandRegistry) -> Option<CompletionItem> {
        let palette = self.palette.as_ref()?;
        self.palette_candidates_with_registry(registry)
            .get(palette.selected)
            .cloned()
    }

    #[cfg(test)]
    pub fn palette_enter(&mut self) -> bool {
        let registry = test_registry();
        self.palette_enter_with_registry(&registry)
    }

    pub fn palette_enter_with_registry(&mut self, registry: &CommandRegistry) -> bool {
        let Some(item) = self.palette_selected_item(registry) else {
            return false;
        };
        match item {
            CompletionItem::Group(group) => {
                let descriptor = registry.group(&group).expect("completion group exists");
                self.prompt_history.reset_browsing();
                self.input = format!("{} ", descriptor.path().display());
                self.palette = Some(PaletteState {
                    path: descriptor.path().clone(),
                    selected: 0,
                    selected_key: None,
                    argument_command: None,
                    dismissed: false,
                    statusline_editor: false,
                });
                true
            }
            CompletionItem::Command(command) => {
                if command.as_str() == STATUSLINE_COMMAND {
                    self.statusline_draft = Some(self.statusline);
                    self.prompt_history.reset_browsing();
                    self.input = "/statusline ".to_string();
                    self.palette = Some(PaletteState {
                        path: CommandPath::root(),
                        selected: 0,
                        selected_key: None,
                        argument_command: None,
                        dismissed: false,
                        statusline_editor: true,
                    });
                    return true;
                }
                if command.as_str() == MODEL_SELECT_COMMAND {
                    self.open_model_picker();
                    return true;
                }
                if command.as_str() == AGENT_SELECT_COMMAND {
                    self.open_agent_picker();
                    return true;
                }
                if command.as_str() == PROVIDER_ADD_COMMAND {
                    self.open_provider_setup();
                    return true;
                }
                let descriptor = registry
                    .command(&command)
                    .expect("completion command exists");
                if matches!(
                    descriptor.schema(),
                    ArgumentSchema::Enum(_) | ArgumentSchema::OptionalEnum(_)
                ) {
                    self.prompt_history.reset_browsing();
                    self.input = format!("{} ", descriptor.path().display());
                    self.palette = Some(PaletteState {
                        path: descriptor.path().clone(),
                        selected: 0,
                        selected_key: None,
                        argument_command: Some(command),
                        dismissed: false,
                        statusline_editor: false,
                    });
                    true
                } else {
                    false
                }
            }
            CompletionItem::ArgumentValue { .. } => false,
        }
    }

    #[cfg(test)]
    pub fn palette_left(&mut self) -> bool {
        let registry = test_registry();
        self.palette_left_with_registry(&registry)
    }

    pub fn palette_left_with_registry(&mut self, registry: &CommandRegistry) -> bool {
        let Some(palette) = self.palette.as_mut() else {
            return false;
        };
        if palette.path.is_root() {
            return false;
        }
        let old = palette.path.clone();
        let Some(parent) = old.parent() else {
            return false;
        };
        palette.path = parent;
        palette.argument_command = None;
        palette.selected = 0;
        palette.selected_key = None;
        palette.dismissed = false;
        self.prompt_history.reset_browsing();
        self.input = if palette.path.is_root() {
            "/".to_string()
        } else {
            format!("{} ", palette.path.display())
        };
        self.refresh_palette(registry);
        true
    }

    pub fn set_command_error(&mut self, error: CommandParseError) {
        self.command_error = Some(error);
        if let Some(palette) = self.palette.as_mut() {
            palette.dismissed = false;
        }
    }
    pub fn command_error(&self) -> Option<&CommandParseError> {
        self.command_error.as_ref()
    }
    pub fn clear_command_error(&mut self) {
        self.command_error = None;
    }
    pub fn set_layout(&mut self, layout: UiLayout) -> bool {
        if self.layout == layout {
            false
        } else {
            self.layout = layout;
            self.cement_session_update(format!("Layout changed to {}", layout.label()));
            true
        }
    }

    /// Reconcile `palette` with the current input so state can't drift. Called
    /// from every input mutation. All `selected` clamping lives here, never in
    /// key handlers.
    fn refresh_palette(&mut self, registry: &CommandRegistry) {
        self.command_error = None;
        if !self.input.starts_with('/') {
            self.palette = None;
            return;
        }
        let words = self.input[1..].split_whitespace().collect::<Vec<_>>();
        let trailing_space = self.input.chars().last().is_some_and(char::is_whitespace);
        let mut desired_path = CommandPath::root();
        let mut argument_command = None;
        for length in (1..=words.len()).rev() {
            if let Some(command) = registry.commands().iter().find(|command| {
                command.path().starts_with(&words[..length])
                    && command.path().segment_count() == length
            }) {
                if matches!(
                    command.schema(),
                    ArgumentSchema::Enum(_) | ArgumentSchema::OptionalEnum(_)
                ) && (trailing_space || words.len() > length)
                {
                    desired_path = command.path().clone();
                    argument_command = Some(command.id().clone());
                }
                break;
            }
            if let Some(group) = registry.groups().iter().find(|group| {
                group.path().starts_with(&words[..length]) && group.path().segment_count() == length
            }) {
                if trailing_space {
                    desired_path = group.path().clone();
                }
                break;
            }
        }
        let old_selected = self
            .palette
            .as_ref()
            .and_then(|palette| palette.selected_key.clone());
        let should_open = self.palette.is_none();
        if should_open {
            self.palette = Some(PaletteState {
                path: desired_path.clone(),
                selected: 0,
                selected_key: None,
                argument_command: argument_command.clone(),
                dismissed: false,
                statusline_editor: false,
            });
        } else if let Some(palette) = self.palette.as_mut()
            && palette.path != desired_path
        {
            palette.path = desired_path.clone();
            palette.argument_command = argument_command.clone();
            palette.selected = 0;
            palette.selected_key = None;
        }
        if let Some(palette) = self.palette.as_mut() {
            palette.argument_command = argument_command.clone();
            palette.dismissed = false;
        }
        let candidates = self.palette_candidates_with_registry(registry);
        let selected = old_selected
            .and_then(|key| candidates.iter().position(|candidate| candidate == &key))
            .unwrap_or_else(|| self.palette_initial_selection(registry, &candidates));
        let selected_key = candidates.get(selected).cloned();
        let Some(palette) = self.palette.as_mut() else {
            return;
        };
        palette.selected = selected;
        palette.selected_key = selected_key;
    }

    fn palette_initial_selection(
        &self,
        registry: &CommandRegistry,
        candidates: &[CompletionItem],
    ) -> usize {
        if candidates.is_empty() {
            return 0;
        }
        let preferred = self
            .palette
            .as_ref()
            .filter(|palette| palette.argument_command.is_none())
            .and_then(|palette| registry.palette_best_match(&palette.path, self.palette_prefix()))
            .and_then(|best| candidates.iter().position(|candidate| candidate == &best))
            .unwrap_or(0);
        if matches!(
            self.palette_item_availability(registry, &candidates[preferred]),
            CommandAvailability::Available
        ) {
            return preferred;
        }
        candidates
            .iter()
            .position(|candidate| {
                matches!(
                    self.palette_item_availability(registry, candidate),
                    CommandAvailability::Available
                )
            })
            .unwrap_or(preferred)
    }

    pub fn submit_input(&mut self) -> Option<String> {
        // Refuse outside `Idle`: a submission while `Busy` races the live
        // turn and one while `Cancelling` races the still-live old task
        // (`transition`'s `AwaitingLlm` arm silently drops an unexpected
        if self.input.is_empty() || !matches!(self.busy, BusyState::Idle) {
            return None;
        }

        let input = std::mem::take(&mut self.input);
        // Only a prompt that actually left the composer is worth recalling:
        // the refusal guards above (empty, non-idle) return before this line.
        self.prompt_history.record(&input);
        self.restored_steer_prefix_bytes = 0;
        self.steer_notice = None;
        self.palette = None;
        self.tick = 0;
        self.reasoning_started_tick = None;
        self.model_updated_tick = None;
        let detail = Some(self.spinner_detail());
        self.transcript.cement(LiveContent::Echo(input.clone()));
        self.transcript.replace_live(LiveContent::Spinner {
            label: "Thinking".to_string(),
            detail,
        });
        self.busy = BusyState::Busy;
        Some(input)
    }

    pub(crate) fn submit_steer(&mut self) -> Option<SteerRequest> {
        if self.input.is_empty() || !matches!(self.busy, BusyState::Busy) {
            return None;
        }
        if self.pending_steers.len() >= MAX_PENDING_STEERS {
            self.steer_notice = Some(format!("At most {MAX_PENDING_STEERS} pending steers"));
            return None;
        }
        let pending_bytes = self
            .pending_steers
            .iter()
            .map(|steer| steer.text.len())
            .sum::<usize>();
        if pending_bytes.saturating_add(self.input.len()) > MAX_PENDING_STEER_BYTES {
            self.steer_notice = Some("Pending steers exceed the 32 KiB limit".to_string());
            return None;
        }

        let text = std::mem::take(&mut self.input);
        // A steer is real user-authored text typed at the composer; excluding
        // it would make Up miss recent work during a long turn. All refusal
        // paths above return early, so only accepted steers are recalled.
        self.prompt_history.record(&text);
        self.restored_steer_prefix_bytes = 0;
        let id = SteerId::from(uuid::Uuid::new_v4().to_string());
        self.pending_steers.push(PendingSteer {
            id: id.clone(),
            text: text.clone(),
        });
        self.palette = None;
        self.steer_notice = None;
        Some(SteerRequest::new(id, text))
    }

    pub(crate) fn pending_steers(&self) -> impl Iterator<Item = &PendingSteer> {
        self.pending_steers.iter()
    }

    pub(crate) fn steer_notice(&self) -> Option<&str> {
        self.steer_notice.as_deref()
    }

    pub(crate) fn apply_steer(&mut self, id: &SteerId) {
        let Some(index) = self.pending_steers.iter().position(|steer| &steer.id == id) else {
            return;
        };
        let steer = self.pending_steers.remove(index);
        self.transcript.settle_and_cement();
        self.transcript.cement(LiveContent::Echo(steer.text));
        self.steer_notice = None;
    }

    pub(crate) fn reject_steer(&mut self, id: &SteerId, reason: SteerRejection) {
        let Some(index) = self.pending_steers.iter().position(|steer| &steer.id == id) else {
            return;
        };
        let steer = self.pending_steers.remove(index);
        let insertion = if self.restored_steer_prefix_bytes == 0 {
            if self.input.is_empty() {
                steer.text
            } else {
                format!("{}\n\n", steer.text)
            }
        } else if self.restored_steer_prefix_bytes == self.input.len() {
            format!("\n\n{}", steer.text)
        } else {
            format!("{}\n\n", steer.text)
        };
        let offset = self.restored_steer_prefix_bytes.min(self.input.len());
        self.input.insert_str(offset, &insertion);
        self.restored_steer_prefix_bytes = offset + insertion.len();
        self.steer_notice = Some(steer_rejection_message(reason).to_string());
    }

    pub fn is_busy(&self) -> bool {
        !matches!(self.busy, BusyState::Idle)
    }

    /// Whether the engine has been asked to stop but has not yet confirmed —
    /// distinct from plain `is_busy` so the composer can refuse a submission
    /// specifically in this window (see `BusyState::Cancelling`) rather than
    /// on every busy tick.
    pub fn is_cancelling(&self) -> bool {
        matches!(self.busy, BusyState::Cancelling)
    }

    /// Shift+Tab: ask the engine for the next agent in catalog order.
    ///
    /// Returns an effect rather than mutating `agent`, because a switch is the
    /// engine's to grant. The predecessor of this method flipped a label and
    /// told the user the mode had changed while the engine kept running the
    /// old agent's tools.
    pub fn cycle_agent(&mut self) -> Option<UiEffect> {
        if self.pending_agent_switch.is_some() || self.agent_choices.len() < 2 {
            return None;
        }
        let index = self
            .agent_choices
            .iter()
            .position(|choice| choice.name == self.agent)
            .unwrap_or(0);
        let next = self.agent_choices[(index + 1) % self.agent_choices.len()]
            .name
            .clone();
        self.request_agent_switch(next, true)
    }

    pub fn cycle_layout(&mut self) {
        self.set_layout(self.layout.cycle());
    }

    /// Record the active model id (see `.model`). Called at bootstrap and by
    /// `/model` dispatch; the string shown in the status line and later persisted
    /// as `default_model`.
    pub fn set_model(&mut self, id: String) {
        self.model = id;
        self.model_no_longer_listed = false;
    }

    pub fn set_reasoning_effort(&mut self, effort: Option<ReasoningEffort>) {
        self.reasoning_effort = effort;
    }

    pub fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.reasoning_effort
    }

    pub fn set_model_catalog(&mut self, models: &BTreeMap<String, ModelDescriptor>) {
        let choices: Vec<ModelChoice> = models.values().map(ModelChoice::from_descriptor).collect();
        self.model_choices = choices.clone();
        if let Some(picker) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::model_picker_mut)
        {
            picker.replace_models(choices, self.model_provider_names.clone());
        }
    }

    pub fn set_model_provider_names(&mut self, providers: Vec<String>) {
        self.model_provider_names = providers;
        if let Some(picker) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::model_picker_mut)
        {
            picker.replace_models(
                self.model_choices.clone(),
                self.model_provider_names.clone(),
            );
        }
    }

    pub fn set_model_refresh_enabled(&mut self, enabled: bool) {
        self.model_refresh_enabled = enabled;
        if !enabled {
            self.model_refreshing = false;
        }
    }

    pub(crate) fn model_refresh_enabled(&self) -> bool {
        self.model_refresh_enabled
    }

    pub fn begin_model_refresh(&mut self) {
        if !self.model_refresh_enabled {
            return;
        }
        self.model_refreshing = true;
        if let Some(picker) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::model_picker_mut)
        {
            picker.set_refreshing(true);
        }
    }

    pub fn model_no_longer_listed(&self) -> bool {
        self.model_no_longer_listed
    }

    pub fn mark_model_listing(&mut self, models: &BTreeMap<String, ModelDescriptor>) {
        self.model_no_longer_listed = !self.model.is_empty() && !models.contains_key(&self.model);
    }

    pub fn open_model_picker(&mut self) {
        if self.pending_model_switch.is_some() {
            return;
        }
        self.palette = None;
        self.prompt_history.reset_browsing();
        self.input.clear();
        self.command_error = None;
        self.modals.set_overlay(OverlayState::model_picker(
            ModelPickerState::with_provider_names(
                self.model_choices.clone(),
                self.model_provider_names.clone(),
                &self.model,
                self.reasoning_effort,
            ),
        ));
        if let Some(picker) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::model_picker_mut)
        {
            picker.set_refreshing(self.model_refreshing);
            picker.set_refresh(self.model_refresh.clone());
        }
    }

    pub fn model_picker(&self) -> Option<&ModelPickerState> {
        self.modals.overlay()?.model_picker_ref()
    }

    /// The clock the picker measures catalog freshness against. Advanced from
    /// the tick loop so one frame renders one instant.
    pub(crate) fn now_unix(&self) -> u64 {
        self.now_unix
    }

    pub(crate) fn observe_now(&mut self, now_unix: u64) {
        self.now_unix = now_unix;
    }

    pub fn open_provider_setup(&mut self) {
        self.palette = None;
        self.prompt_history.reset_browsing();
        // The composer is cleared and stays unused for the whole flow: the key
        // is typed into the overlay's own buffer, never into `input`, because
        // `submit_input` cements the composer to the transcript and persists
        // it to `pluto.db`.
        self.input.clear();
        self.command_error = None;
        self.modals
            .set_overlay(OverlayState::provider_setup(ProviderSetupState::new(
                self.provider_choices.clone(),
            )));
    }

    pub fn provider_setup(&self) -> Option<&ProviderSetupState> {
        self.modals.overlay()?.provider_setup_ref()
    }

    /// The provider was added. Close the overlay and record it in the
    /// transcript, since the setup UI itself leaves no trace.
    pub fn finish_provider_setup(&mut self, summary: &str) {
        if matches!(self.modals.overlay(), Some(OverlayState::ProviderSetup(_))) {
            self.modals.close_overlay();
        }
        self.cement_session_update(summary.to_string());
    }

    /// The runtime refused. Hand the reason back to the overlay so the user
    /// can correct it in place rather than reopening and starting over.
    pub fn fail_provider_setup(&mut self, reason: String) {
        match self
            .modals
            .overlay_mut()
            .and_then(OverlayState::provider_setup_mut)
        {
            Some(setup) => setup.fail(reason),
            // The overlay was closed under the in-flight request. The result
            // still has to be visible, or the attempt vanishes silently.
            None => self.cement_session_update(format!("Adding the provider failed: {reason}")),
        }
    }

    pub fn set_agent_catalog(&mut self, agents: Vec<AgentChoice>) {
        self.agent_choices = agents;
    }

    pub fn set_provider_catalog(&mut self, providers: Vec<ProviderOption>) {
        self.provider_choices = providers;
    }

    pub fn agent_choices(&self) -> &[AgentChoice] {
        &self.agent_choices
    }

    pub fn open_agent_picker(&mut self) {
        if self.pending_agent_switch.is_some() {
            return;
        }
        self.palette = None;
        self.prompt_history.reset_browsing();
        self.input.clear();
        self.command_error = None;
        self.modals
            .set_overlay(OverlayState::agent_picker(AgentPickerState::new(
                self.agent_choices.clone(),
                &self.agent,
            )));
    }

    pub fn agent_picker(&self) -> Option<&AgentPickerState> {
        self.modals.overlay()?.agent_picker_ref()
    }

    /// Open the `/resume` picker over the sessions the runtime reported.
    ///
    /// The list arrives from the effect executor (which reads the engine's
    /// history store) as a `UiCommand`, mirroring the provider-setup
    /// handoff; the model itself stays store-free. The current session is
    /// marked, and it is legal to select it back, so the picker's contract is
    /// the uniform "Enter resumes the highlighted row".
    pub fn open_resume_picker(&mut self, sessions: Vec<SessionChoice>) {
        self.palette = None;
        self.prompt_history.reset_browsing();
        self.input.clear();
        self.command_error = None;
        let current = (!self.session_id.is_empty()).then(|| self.session_id.clone());
        self.modals
            .set_overlay(OverlayState::session_picker(SessionPickerState::new(
                sessions, current,
            )));
    }

    pub fn session_picker(&self) -> Option<&SessionPickerState> {
        self.modals.overlay()?.session_picker_ref()
    }

    /// Open `/permissions` over this workspace's persisted grants.
    ///
    /// Populated by the runtime for the same reason the resume picker is: the
    /// model stays store-free, so the store read happens at the effect
    /// boundary and arrives back as already-rendered rows.
    pub fn open_permissions_picker(&mut self, grants: Vec<GrantChoice>) {
        self.palette = None;
        self.prompt_history.reset_browsing();
        self.input.clear();
        self.command_error = None;
        self.modals.set_overlay(OverlayState::permissions_picker(
            PermissionsPickerState::new(grants),
        ));
    }

    pub fn permissions_picker(&self) -> Option<&PermissionsPickerState> {
        self.modals.overlay()?.permissions_picker_ref()
    }

    /// Drop a revoked grant's row once the store has confirmed the deletion.
    ///
    /// Closes the overlay when the last grant goes, so an empty list does not
    /// sit there implying there is still something to revoke.
    pub fn on_grant_revoked(&mut self, id: &str) {
        let Some(picker) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::permissions_picker_mut)
        else {
            return;
        };
        picker.remove(id);
        if picker.is_empty() {
            self.modals.close_overlay();
        }
    }

    pub fn plan_handoff(&self) -> Option<&PlanHandoffState> {
        self.modals.overlay()?.plan_handoff_ref()
    }

    pub(crate) fn open_plan_handoff(&mut self, artifact: crate::ui::contract::PlanArtifact) {
        self.palette = None;
        self.prompt_history.reset_browsing();
        self.input.clear();
        self.command_error = None;
        self.modals
            .set_overlay(OverlayState::plan_handoff(PlanHandoffState::new(artifact)));
    }

    /// Register a non-overlay agent switch, such as `/agent <name>` or
    /// Shift+Tab.
    pub(crate) fn request_agent_switch(&mut self, name: String, persist: bool) -> Option<UiEffect> {
        self.prepare_overlay_effect(UiEffect::RequestAgentSwitch { name, persist })
    }

    /// The engine applied the switch. Only here does `agent` move.
    pub(crate) fn accept_agent_switch(&mut self, name: String) -> Option<UiEffect> {
        // A queued switch lands one turn after it was requested, by which time
        // `pending_agent_switch` has been cleared by the queue notice. So the
        // acceptance is honoured either way, and `persist` defaults to true for
        // the queued case — the user asked for it, the delay was ours.
        let persist = self.pending_agent_switch.take().map_or_else(
            || self.queued_agent_persist.take().unwrap_or(true),
            |intent| intent.persist,
        );
        self.queued_agent = None;
        let unchanged = self.agent == name;
        if !unchanged {
            self.agent = name;
            self.cement_session_update(format!("Agent changed to {}", self.agent));
        }
        if self.pending_plan_handoff.take().is_some() {
            return Some(UiEffect::SubmitPrompt(
                IMPLEMENTATION_HANDOFF_INSTRUCTION.to_string(),
            ));
        }
        if unchanged {
            return None;
        }
        persist.then_some(UiEffect::PersistPreferences)
    }

    /// The engine accepted the switch but a turn is in flight.
    ///
    /// The pending intent is released here: the request has been answered, and
    /// holding it would block the user from queueing a different agent before
    /// the turn ends.
    pub(crate) fn queue_agent_switch(&mut self, name: String) {
        self.queued_agent_persist = Some(
            self.pending_agent_switch
                .take()
                .is_none_or(|intent| intent.persist),
        );
        self.cement_session_update(format!(
            "Agent switch to {name} queued; applies when this turn ends"
        ));
        self.queued_agent = Some(name);
    }

    pub(crate) fn reject_agent_switch(&mut self, name: &str, reason: String) {
        self.pending_agent_switch = None;
        self.queued_agent_persist = None;
        self.pending_plan_handoff = None;
        self.queued_agent = None;
        self.cement_session_update(format!("Agent switch to {name} rejected: {reason}"));
    }

    pub fn overlay(&self) -> Option<&OverlayState> {
        self.modals.overlay()
    }

    /// The modal that is on screen. The renderer and the key router must both
    /// ask this — never `overlay()`/`approval()`, which report presence rather
    /// than frontness and disagreed with each other when both were `Some`.
    pub(crate) fn active_modal(&self) -> Option<&Modal> {
        self.modals.top()
    }

    #[cfg(test)]
    pub(crate) fn pending_model_switch(&self) -> Option<&ModelSwitchIntent> {
        self.pending_model_switch.as_ref()
    }

    /// Route input to the active overlay before any other UI behavior.
    pub(crate) fn handle_overlay_key(&mut self, key: Key) -> Vec<UiEffect> {
        let Some(overlay) = self.modals.overlay_mut() else {
            return Vec::new();
        };
        let action = overlay.handle_key(key);
        match action {
            OverlayAction::Noop => Vec::new(),
            OverlayAction::Close => {
                self.modals.close_overlay();
                Vec::new()
            }
            OverlayAction::Emit(effect) => self.handle_overlay_effect(effect).into_iter().collect(),
            OverlayAction::CloseAndEmit(effect) => {
                self.modals.close_overlay();
                self.handle_overlay_effect(effect).into_iter().collect()
            }
        }
    }

    fn handle_overlay_effect(&mut self, effect: UiEffect) -> Option<UiEffect> {
        if let UiEffect::ModelSelectionRejected { id, reason } = &effect {
            let target = if id.is_empty() {
                "the current model filter".to_string()
            } else {
                format!("model {id:?}")
            };
            self.cement_session_update(format!("Cannot select {target}: {reason}"));
            return None;
        }
        let UiEffect::PlanHandoff { choice, artifact } = effect else {
            return self.prepare_overlay_effect(effect);
        };
        match choice {
            PlanHandoffChoice::ImplementHere => {
                self.pending_plan_handoff = Some(artifact);
                self.prepare_overlay_effect(UiEffect::RequestAgentSwitch {
                    name: "build".to_string(),
                    persist: false,
                })
            }
            PlanHandoffChoice::ImplementInNewSession => Some(UiEffect::LaunchSession(
                SessionLaunch::fresh("build", artifact),
            )),
            PlanHandoffChoice::ModifyPlan => {
                self.prompt_history.reset_browsing();
                self.input.clear();
                self.transcript.cement(LiveContent::Notice(
                    "What would you like to change in the plan?".to_string(),
                ));
                None
            }
        }
    }

    fn prepare_overlay_effect(&mut self, effect: UiEffect) -> Option<UiEffect> {
        if matches!(&effect, UiEffect::RefreshModels { .. }) && !self.model_refresh_enabled {
            return None;
        }
        if matches!(&effect, UiEffect::RefreshModels { .. }) {
            self.begin_model_refresh();
        }
        if let UiEffect::RequestAgentSwitch { name, persist } = &effect {
            // One request in flight at a time, so a burst of Shift+Tab presses
            // cannot leave the screen holding an intent for an agent the engine
            // never heard about.
            if self.pending_agent_switch.is_some() {
                return None;
            }
            self.pending_agent_switch = Some(AgentSwitchIntent {
                name: name.clone(),
                persist: *persist,
            });
        }
        if let UiEffect::RequestModelSwitch {
            id,
            reasoning_effort,
            persist,
        } = &effect
        {
            if self.pending_model_switch.is_some() {
                return None;
            }
            self.pending_model_switch = Some(ModelSwitchIntent {
                id: id.clone(),
                reasoning_effort: *reasoning_effort,
                persist: *persist,
            });
        }
        Some(effect)
    }

    /// Register a non-overlay model switch, such as `/model`.
    pub(crate) fn request_model_switch(
        &mut self,
        id: String,
        reasoning_effort: Option<ReasoningEffort>,
        persist: bool,
    ) -> Option<UiEffect> {
        self.prepare_overlay_effect(UiEffect::RequestModelSwitch {
            id,
            reasoning_effort,
            persist,
        })
    }

    pub(crate) fn accept_model_switch(
        &mut self,
        id: String,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Option<UiEffect> {
        let Some(intent) = self.pending_model_switch.as_ref() else {
            tracing::warn!(model = %id, "ignored model switch acknowledgement without a pending request");
            return None;
        };
        if intent.id != id || intent.reasoning_effort != reasoning_effort {
            tracing::warn!(
                requested = %intent.id,
                accepted = %id,
                "ignored mismatched model switch acknowledgement"
            );
            return None;
        }
        let persist = intent.persist;
        self.pending_model_switch = None;
        self.set_model(id);
        // A session held open for want of a selection is now complete. The
        // engine accepted the switch, which means it resolved the model to a
        // registered provider — the exact condition the block was waiting on.
        if self.prompt_block == Some(PromptBlock::NoModel) {
            self.prompt_block = None;
        }
        self.cement_session_metadata_update(persist);
        self.set_reasoning_effort(reasoning_effort);
        persist.then_some(UiEffect::PersistPreferences)
    }

    pub(crate) fn reject_model_switch(&mut self, id: &str, reason: String) {
        let Some(intent) = self.pending_model_switch.as_ref() else {
            tracing::warn!(model = %id, "ignored model switch rejection without a pending request");
            return;
        };
        if intent.id != id {
            tracing::warn!(requested = %intent.id, rejected = %id, "ignored mismatched model switch rejection");
            return;
        }
        self.pending_model_switch = None;
        self.on_model_switch_rejected(format!("Model switch to {id} rejected: {reason}"));
    }

    /// Bootstrap the header after preferences are applied and before restored
    /// history. A session gets exactly one root header.
    pub fn start_session(&mut self, session_id: impl Into<String>, tip: impl Into<String>) {
        if self
            .transcript()
            .cemented()
            .iter()
            .any(|item| matches!(item.content, LiveContent::SessionHeader { .. }))
        {
            return;
        }
        let session_id = session_id.into();
        self.session_id = session_id.clone();
        self.transcript.cement(LiveContent::SessionHeader {
            session_id,
            model: self.model.clone(),
            tip: tip.into(),
        });
    }

    /// Record `/model` after the new id has been accepted by the reducer.
    /// Note the new model, and whether the choice outlives the session.
    ///
    /// The scope is stated because it is not otherwise observable: a
    /// session-only switch and a saved one look identical afterwards, and the
    /// default is now the session-only one. Without this the user has no way
    /// to tell whether `config.toml` moved short of opening it.
    pub(crate) fn cement_session_metadata_update(&mut self, persisted: bool) {
        let scope = if persisted {
            " (saved to config)"
        } else {
            " (this session only)"
        };
        self.cement_session_update(format!("Model changed to {}{scope}", self.model));
    }

    fn cement_session_update(&mut self, message: String) {
        if !self
            .transcript()
            .cemented()
            .iter()
            .any(|item| matches!(item.content, LiveContent::SessionHeader { .. }))
        {
            return;
        }
        self.transcript.cement(LiveContent::SessionUpdate(message));
    }

    pub fn tick(&mut self) {
        if self.busy != BusyState::Idle {
            self.tick = self.tick.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    /// Models routinely open by narrating the prompt back. Because the heading
    /// is pinned for the whole segment, such a sentence would sit above the
    /// rail restating what the user typed one line above it.
    #[test]
    fn pinned_headings_skip_sentences_that_restate_the_request() {
        use super::first_complete_headline;
        assert_eq!(
            first_complete_headline(
                "The user is asking me to solve fibonacci in typescript. \
                 I will write the file and run it. "
            )
            .as_deref(),
            Some("I will write the file and run it.")
        );
        assert_eq!(
            first_complete_headline("The user says \"run it\". Running the script now. ")
                .as_deref(),
            Some("Running the script now.")
        );
        // A sentence that merely mentions the user is not a restatement.
        assert_eq!(
            first_complete_headline("Checking what the user config sets. ").as_deref(),
            Some("Checking what the user config sets.")
        );
        // Nothing but restatement leaves the heading unset, which renders the
        // neutral `Working…` label rather than an empty rail heading.
        assert_eq!(
            first_complete_headline("The user wants a file. The user is asking for it. "),
            None
        );
        // Skipping a restatement must not promote a fragment of it. The
        // splitter breaks on the period inside the quote, leaving `fix that".`
        // as the next candidate; it starts lowercase and says one thing.
        assert_eq!(
            first_complete_headline(
                "The user is asking to fix a bug: \"toggling renders an inconsistent gap. \
                 fix that\". I will read the statusline component. "
            )
            .as_deref(),
            Some("I will read the statusline component.")
        );
        // Bare acknowledgements are sentences but not headings.
        assert_eq!(
            first_complete_headline("Good. Now I will run the suite. ").as_deref(),
            Some("Now I will run the suite.")
        );
    }

    use super::{
        ActivityDetail, BusyState, CementedItem, LiveContent, MAX_TOOL_BODY_LINES, PromptBlock,
        Rail, ReasoningState, Screen, UiEffect, UiLayout, paragraph_boundary,
    };
    use crate::ui::command::test_registry;
    use pluto_engine::agent::{AgentEvent, ToolStatus};
    use pluto_engine::history::{Message as StoredMessage, Role};

    #[test]
    fn reasoning_headline_waits_for_a_chunk_split_sentence_boundary() {
        let mut reasoning = ReasoningState::new("Inspecting the UI state.".to_string());
        assert_eq!(reasoning.headline(), None);
        reasoning.push_str(" transitions continue");
        assert_eq!(reasoning.headline(), Some("Inspecting the UI state."));
    }

    #[test]
    fn reasoning_headline_uses_latest_complete_sentence_and_keeps_incomplete_tail() {
        let mut reasoning =
            ReasoningState::new("First observation. Second conclusion! unfinished".to_string());
        assert_eq!(reasoning.headline(), Some("Second conclusion!"));
        reasoning.push_str(" tail");
        assert_eq!(reasoning.headline(), Some("Second conclusion!"));
        reasoning.push_str("? ");
        assert_eq!(reasoning.headline(), Some("unfinished tail?"));
    }

    #[test]
    fn compact_activity_pins_the_first_complete_reasoning_sentence() {
        let mut activity = super::ActivityState::new();
        activity.push_reasoning("First observation. Second conclusion. ");
        assert_eq!(activity.heading.as_deref(), Some("First observation."));
        assert_eq!(activity.reasoning.headline(), Some("Second conclusion."));
    }

    #[test]
    fn reasoning_headline_normalizes_lines_markdown_and_unicode() {
        let reasoning = ReasoningState::new(
            "##   Inspecting   日本語 state\n- Checking café output\n".to_string(),
        );
        assert_eq!(reasoning.headline(), Some("Checking café output"));
        assert_eq!(
            reasoning.text(),
            "##   Inspecting   日本語 state\n- Checking café output\n"
        );
    }

    #[test]
    fn layout_cycles_transcript_zen() {
        let mut screen = Screen::new();
        assert_eq!(screen.layout, UiLayout::Transcript);
        screen.cycle_layout();
        assert_eq!(screen.layout, UiLayout::Zen);
        screen.cycle_layout();
        assert_eq!(screen.layout, UiLayout::Transcript);
    }

    #[test]
    fn legacy_layout_labels_map_to_transcript() {
        assert_eq!(UiLayout::from_label("classic"), Some(UiLayout::Transcript));
        assert_eq!(UiLayout::from_label("hybrid"), Some(UiLayout::Transcript));
        assert_eq!(UiLayout::from_label("zen"), Some(UiLayout::Zen));
    }

    /// Cycling asks; it does not decide. The predecessor of this method
    /// mutated the label directly and told the user the mode had changed while
    /// the engine kept running the previous agent's tools.
    #[test]
    fn cycling_requests_the_next_agent_without_moving_the_active_one() {
        let mut screen = Screen::new();
        screen.set_agent_catalog(vec![
            crate::ui::agent_picker::AgentChoice::new("build", None, "built-in"),
            crate::ui::agent_picker::AgentChoice::new("plan", None, "built-in"),
        ]);

        let effect = screen.cycle_agent().expect("a switch request");

        assert_eq!(
            effect,
            UiEffect::RequestAgentSwitch {
                name: "plan".to_string(),
                persist: true
            }
        );
        assert_eq!(screen.agent, "build");
    }

    #[test]
    fn cycling_wraps_and_refuses_while_a_request_is_in_flight() {
        let mut screen = Screen::new();
        screen.set_agent_catalog(vec![
            crate::ui::agent_picker::AgentChoice::new("build", None, "built-in"),
            crate::ui::agent_picker::AgentChoice::new("plan", None, "built-in"),
        ]);

        assert!(screen.cycle_agent().is_some());
        // Second press before the engine answers must not queue a second
        // request for an agent the engine has not heard about.
        assert!(screen.cycle_agent().is_none());

        screen.accept_agent_switch("plan".to_string());
        assert_eq!(screen.agent, "plan");
        let effect = screen.cycle_agent().expect("wraps to the first agent");
        assert_eq!(
            effect,
            UiEffect::RequestAgentSwitch {
                name: "build".to_string(),
                persist: true
            }
        );
    }

    #[test]
    fn a_lone_agent_has_nothing_to_cycle_to() {
        let mut screen = Screen::new();
        screen.set_agent_catalog(vec![crate::ui::agent_picker::AgentChoice::new(
            "build", None, "built-in",
        )]);
        assert!(screen.cycle_agent().is_none());
    }

    /// The queue must leave a durable trace. A statusline marker alone
    /// disappears the moment the switch lands, and the user's evidence that
    /// their keystroke registered goes with it.
    #[test]
    fn a_queued_switch_is_cemented_and_marked_before_it_lands() {
        let mut screen = Screen::new();
        screen.start_session("s", "tip");
        screen.set_agent_catalog(vec![
            crate::ui::agent_picker::AgentChoice::new("build", None, "built-in"),
            crate::ui::agent_picker::AgentChoice::new("plan", None, "built-in"),
        ]);
        screen.cycle_agent();

        screen.queue_agent_switch("plan".to_string());

        assert_eq!(screen.queued_agent.as_deref(), Some("plan"));
        assert_eq!(screen.agent, "build");
        assert!(screen.transcript().cemented().iter().any(|item| matches!(
            &item.content,
            LiveContent::SessionUpdate(text) if text.contains("queued")
        )));

        screen.accept_agent_switch("plan".to_string());
        assert_eq!(screen.agent, "plan");
        assert_eq!(screen.queued_agent, None);
    }

    #[test]
    fn a_rejected_switch_leaves_the_active_agent_and_says_why() {
        let mut screen = Screen::new();
        screen.start_session("s", "tip");
        screen.reject_agent_switch("ghost", "unknown agent".to_string());

        assert_eq!(screen.agent, "build");
        assert!(screen.transcript().cemented().iter().any(|item| matches!(
            &item.content,
            LiveContent::SessionUpdate(text) if text.contains("unknown agent")
        )));
    }

    #[test]
    fn session_header_precedes_history_and_transitions_append_compact_updates() {
        let mut screen = Screen::new();
        screen.set_model("provider/initial".to_string());
        screen.start_session("session-id", "stable tip");
        screen.restore(
            &[StoredMessage {
                role: Role::User,
                content: "restored".to_string(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            }],
            1,
        );
        screen.set_model("provider/next".to_string());
        screen.cement_session_metadata_update(false);
        screen.accept_agent_switch("plan".to_string());
        screen.set_layout(UiLayout::Zen);
        assert!(matches!(
            screen.transcript().cemented()[0].content,
            LiveContent::SessionHeader { .. }
        ));
        assert!(matches!(
            screen.transcript().cemented()[1].content,
            LiveContent::Echo(_)
        ));
        assert!(matches!(
            screen.transcript().cemented()[2].content,
            LiveContent::SessionUpdate(_)
        ));
        assert!(matches!(
            screen.transcript().cemented()[3].content,
            LiveContent::SessionUpdate(_)
        ));
        assert!(matches!(
            screen.transcript().cemented()[4].content,
            LiveContent::SessionUpdate(_)
        ));
    }

    #[test]
    fn clear_transcript_keeps_the_session_header_and_model_only() {
        let mut screen = Screen::new();
        screen.set_model("provider/kept".to_string());
        screen.start_session("session-id", "stable tip");
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_tool(2, &long_tool_output("first")));
        screen
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(
                3,
                LiveContent::Echo("a whole conversation".to_string()),
            ));
        // Make `expand_latest` track an id so the clear's cleanup is observable.
        assert!(screen.expand_latest(), "tool is truncated enough to expand");
        assert_eq!(
            screen.transcript().cemented().len(),
            4,
            "header + tool + echo + expansion"
        );

        let id_before = screen.transcript().next_cement_id();
        screen.clear_transcript();

        assert_eq!(
            screen.transcript().cemented().len(),
            1,
            "only the session header survives"
        );
        assert!(matches!(
            screen.transcript().cemented()[0].content,
            LiveContent::SessionHeader { .. }
        ));
        assert_eq!(
            screen.model, "provider/kept",
            "model is session state, not transcript"
        );
        assert_eq!(
            screen.transcript().next_cement_id(),
            id_before,
            "cement ids stay monotonic so the emit-once watermark never regresses"
        );
        // Expansions reference cleared ids; dropping them keeps future
        // `expand_latest` walks clean even though ids keep increasing.
        assert!(
            !screen.expand_latest(),
            "no expandable block survives a clear"
        );
        assert_eq!(screen.transcript().cemented().len(), 1);
    }

    #[test]
    fn clear_transcript_without_a_header_drops_everything() {
        let mut screen = Screen::new();
        screen
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(
                1,
                LiveContent::Echo("no session ever started".to_string()),
            ));
        screen.set_model("provider/kept".to_string());

        screen.clear_transcript();

        assert!(screen.transcript().cemented().is_empty());
        assert_eq!(screen.model, "provider/kept");
    }

    #[test]
    fn a_cleared_transcript_still_stacks_session_updates() {
        let mut screen = Screen::new();
        screen.set_model("provider/kept".to_string());
        screen.start_session("session-id", "stable tip");
        screen
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(2, LiveContent::Echo("old".to_string())));
        screen.clear_transcript();

        // The surviving header keeps `cement_session_update` working, so the
        // session continues to narrate itself after the clear.
        screen.cement_session_metadata_update(false);
        assert!(matches!(
            screen.transcript().cemented().last().unwrap().content,
            LiveContent::SessionUpdate(_)
        ));
    }

    #[test]
    fn phase_switch_cements_previous_content() {
        let mut screen = Screen::new();
        screen.on_text_chunk("answer".to_string());
        screen.on_reasoning_chunk("reason".to_string());

        assert_eq!(
            screen.transcript().live(),
            &LiveContent::Reasoning("reason".into())
        );
        assert_eq!(
            screen.transcript().cemented()[0].content,
            LiveContent::Markdown("answer".to_string())
        );
    }

    #[test]
    fn leading_whitespace_only_text_does_not_split_reasoning_from_the_answer() {
        let mut screen = Screen::new();
        screen.on_reasoning_chunk("reasoning".to_string());
        screen.on_text_chunk("    \n\t\n  \n".to_string());

        assert!(screen.transcript().cemented().is_empty());
        assert_eq!(
            screen.transcript().live(),
            &LiveContent::Reasoning("reasoning".into())
        );

        screen.on_text_chunk("A real answer starts here.".to_string());
        assert_eq!(screen.transcript().cemented().len(), 1);
        // The first chunk carrying text closes the window into a receipt.
        assert!(matches!(
            screen.transcript().cemented()[0].content,
            LiveContent::ThoughtReceipt(_)
        ));
        assert_eq!(
            screen.transcript().live(),
            &LiveContent::Markdown("A real answer starts here.".to_string())
        );
    }

    #[test]
    fn submitting_input_cements_echo_and_starts_spinner() {
        let mut screen = Screen::new();
        screen.input = "ls".to_string();

        assert_eq!(screen.submit_input().as_deref(), Some("ls"));
        assert_eq!(
            screen.transcript().cemented()[0].content,
            LiveContent::Echo("ls".to_string())
        );
        assert_eq!(
            screen.transcript().live(),
            &LiveContent::Spinner {
                label: "Thinking".to_string(),
                detail: Some(screen.spinner_detail()),
            }
        );
        assert!(screen.is_busy());
    }

    /// Submit one prompt and leave the composer idle for the next one — a
    /// successful `submit_input` flips the screen to `Busy`, which would
    /// refuse a second submission.
    fn submit_idle(
        screen: &mut Screen,
        registry: &crate::ui::command::CommandRegistry,
        text: &str,
    ) {
        screen.set_input_with_registry(text, registry);
        assert_eq!(screen.submit_input().as_deref(), Some(text));
        screen.busy = BusyState::Idle;
    }

    #[test]
    fn history_up_and_down_walk_entries_and_restore_the_draft() {
        let registry = test_registry();
        let mut screen = Screen::new();
        for text in ["a", "b"] {
            submit_idle(&mut screen, &registry, text);
        }
        screen.set_input_with_registry("wip", &registry);

        screen.history_previous_with_registry(&registry);
        assert_eq!(screen.input_chars(), "b");
        screen.history_previous_with_registry(&registry);
        assert_eq!(screen.input_chars(), "a");
        screen.history_next_with_registry(&registry);
        assert_eq!(screen.input_chars(), "b");
        // Past the newest entry the draft comes back and browsing ends.
        screen.history_next_with_registry(&registry);
        assert_eq!(screen.input_chars(), "wip");
        // Browsing over, another Down is a no-op on the live composer.
        screen.history_next_with_registry(&registry);
        assert_eq!(screen.input_chars(), "wip");

        // The walk is still intact: Up from the restored draft starts at the
        // newest entry again (the draft is saved fresh, not replayed stale).
        screen.history_previous_with_registry(&registry);
        assert_eq!(screen.input_chars(), "b");
    }

    #[test]
    fn history_is_a_noop_on_empty_history_and_down_without_browsing() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.input = "untouched".to_string();

        screen.history_previous_with_registry(&registry);
        assert_eq!(screen.input_chars(), "untouched");
        screen.history_next_with_registry(&registry);
        assert_eq!(screen.input_chars(), "untouched");
        assert!(screen.prompt_history.entries.is_empty());
    }

    #[test]
    fn history_clamps_at_the_oldest_entry() {
        let registry = test_registry();
        let mut screen = Screen::new();
        for text in ["a", "b", "c"] {
            submit_idle(&mut screen, &registry, text);
        }
        screen.input = "wip".to_string();

        // More Ups than entries: the walk pins at the oldest instead of
        // falling off the top.
        for _ in 0..5 {
            screen.history_previous_with_registry(&registry);
        }
        assert_eq!(screen.input_chars(), "a");
        // And Down still walks forward from the clamped position.
        screen.history_next_with_registry(&registry);
        assert_eq!(screen.input_chars(), "b");
    }

    #[test]
    fn history_dedupes_consecutive_submissions_only() {
        let registry = test_registry();
        let mut screen = Screen::new();
        for text in ["x", "x"] {
            submit_idle(&mut screen, &registry, text);
        }
        assert_eq!(screen.prompt_history.entries.len(), 1);

        // A repeat separated by another prompt is a distinct entry again, the
        // way bash's `ignoredups` treats only adjacent repeats.
        submit_idle(&mut screen, &registry, "y");
        submit_idle(&mut screen, &registry, "x");
        assert_eq!(screen.prompt_history.entries.len(), 3);
        assert_eq!(screen.prompt_history.entries, ["x", "y", "x"]);
    }

    #[test]
    fn history_ignores_whitespace_only_submissions() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.set_input_with_registry("   \n\t ", &registry);
        assert_eq!(screen.submit_input().as_deref(), Some("   \n\t "));
        // The composer accepted and echoed it, but whitespace-only text is not
        // worth recalling.
        screen.busy = BusyState::Idle;
        assert!(screen.prompt_history.entries.is_empty());

        screen.set_input_with_registry("real", &registry);
        screen.submit_input();
        assert_eq!(screen.prompt_history.entries, ["real"]);
        screen.busy = BusyState::Idle;
    }

    #[test]
    fn history_caps_at_max_entries_dropping_the_oldest() {
        let registry = test_registry();
        let mut screen = Screen::new();
        for index in 0..101 {
            submit_idle(&mut screen, &registry, &format!("prompt {index}"));
        }

        assert_eq!(screen.prompt_history.entries.len(), 100);
        // The very first entry was drained; the oldest survivor is prompt 1.
        screen.history_previous_with_registry(&registry);
        assert_eq!(screen.input_chars(), "prompt 100");
        for _ in 0..99 {
            screen.history_previous_with_registry(&registry);
        }
        assert_eq!(screen.input_chars(), "prompt 1");
    }

    #[test]
    fn submitted_steers_are_recorded_for_history_recall() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.busy = BusyState::Busy;
        screen.set_input_with_registry("focus the parser", &registry);

        assert!(screen.submit_steer().is_some());
        assert_eq!(screen.prompt_history.entries, ["focus the parser"]);

        screen.history_previous_with_registry(&registry);
        assert_eq!(screen.input_chars(), "focus the parser");

        // And a *refused* steer (while cancelling, or over the pending cap)
        // leaves nothing behind — the guard is the refusal, not history.
        screen.busy = BusyState::Cancelling;
        screen.set_input_with_registry("dropped", &registry);
        assert!(screen.submit_steer().is_none());
        assert_eq!(screen.prompt_history.entries, ["focus the parser"]);
    }

    #[test]
    fn refused_submissions_are_not_recorded() {
        let registry = test_registry();
        let mut screen = Screen::new();

        // Empty input is refused by `submit_input` itself.
        assert_eq!(screen.submit_input(), None);
        // A submit while cancelling is refused before anything mutates.
        screen.begin_cancel();
        screen.set_input_with_registry("hi", &registry);
        assert_eq!(screen.submit_input(), None);
        assert_eq!(screen.input_chars(), "hi");
        // A prompt blocked at onboarding never reaches `submit_input`.
        let mut blocked = Screen::new();
        blocked.prompt_block = Some(PromptBlock::NoProvider);
        blocked.set_input_with_registry("hi", &registry);
        crate::ui::command::dispatch::submit(&mut blocked, &registry);
        assert_eq!(blocked.input_chars(), "hi");

        assert!(screen.prompt_history.entries.is_empty());
        assert!(blocked.prompt_history.entries.is_empty());

        // None of the refusals poisoned the funnel: a real submit records.
        screen.busy = BusyState::Idle;
        screen.set_input_with_registry("go", &registry);
        assert_eq!(screen.submit_input().as_deref(), Some("go"));
        assert_eq!(screen.prompt_history.entries, ["go"]);
    }

    #[test]
    fn editing_while_browsing_keeps_walking_from_where_you_are() {
        let registry = test_registry();
        let mut screen = Screen::new();
        for text in ["a", "b", "c"] {
            submit_idle(&mut screen, &registry, text);
        }
        screen.input = "wip".to_string();

        screen.history_previous_with_registry(&registry); // "c"
        screen.history_previous_with_registry(&registry); // "b"
        // Edit the recalled entry in place.
        screen.set_input_with_registry("b edited", &registry);
        // Up keeps walking further back rather than resetting to the newest.
        screen.history_previous_with_registry(&registry);
        assert_eq!(screen.input_chars(), "a");
        // Down walks forward through the saved entries as if nothing changed.
        screen.history_next_with_registry(&registry);
        assert_eq!(screen.input_chars(), "b");
        screen.history_next_with_registry(&registry);
        assert_eq!(screen.input_chars(), "c");
        // Past the newest, the original draft returns and browsing ends.
        screen.history_next_with_registry(&registry);
        assert_eq!(screen.input_chars(), "wip");
        assert!(screen.prompt_history.position.is_none());
    }

    /// An empty turn's notice cements like any other block, above whatever
    /// partial stream preceded it: it is the only record the turn leaves, so
    /// it must survive in scrollback, not live only in the live region.
    #[test]
    fn on_notice_cements_above_the_partial_stream_and_clears_busy() {
        let mut screen = Screen::new();
        screen.on_reasoning_chunk("thinking…".to_string());
        screen.on_notice("no reply".to_string());

        assert!(!screen.is_busy());
        assert_eq!(screen.transcript().live(), &LiveContent::Empty);
        assert_eq!(screen.transcript().cemented().len(), 2);
        assert_eq!(
            screen.transcript().cemented()[0].content,
            LiveContent::Reasoning("thinking…".into())
        );
        assert_eq!(
            screen.transcript().cemented()[1].content,
            LiveContent::Notice("no reply".to_string())
        );
    }

    /// A notice ends the turn, so it must leave no tool rendering as running.
    /// Regression: notices used to be reachable only on a first-call empty
    /// reply, where nothing had started; a notice can now close a turn that
    /// dispatched tools, and a call aborted without a result would otherwise
    /// spin forever under a finished turn.
    #[test]
    fn on_notice_clears_a_tool_left_running() {
        let mut screen = Screen::new();
        screen.on_tool_started("t-1".to_string(), "bash".to_string(), "ls".to_string());
        screen.on_notice("no reply".to_string());

        assert!(!screen.is_busy());
        assert!(screen.transcript().running().is_empty());
        assert!(screen.pending_approval().is_none());
        assert_eq!(
            screen
                .transcript()
                .cemented()
                .last()
                .map(|item| &item.content),
            Some(&LiveContent::Notice("no reply".to_string()))
        );
    }

    /// Every rail row a screen holds, cemented and live, as `(id, resolved)`.
    /// Duplication is a property of the whole screen, not of one region, so
    /// the assertions below count across both.
    #[cfg(test)]
    fn rail_rows(screen: &Screen) -> Vec<(String, bool)> {
        screen.transcript().rail_rows()
    }

    #[cfg(test)]
    fn assert_one_row_per_call(screen: &Screen, ids: &[&str]) {
        let rows = rail_rows(screen);
        for id in ids {
            let seen: Vec<&(String, bool)> = rows.iter().filter(|(row, _)| row == id).collect();
            assert_eq!(
                seen.len(),
                1,
                "{id} should occupy exactly one rail row, got {seen:?} (all rows: {rows:?})"
            );
            assert!(seen[0].1, "{id} should be resolved, not frozen at `•`");
        }
    }

    /// Escape used to cement the in-flight rail before swapping in the
    /// cancelling spinner. The frozen rows could never be revised, so each
    /// arriving result was re-pushed into a fresh rail and the same call
    /// rendered twice — once as `•`, once as `✓`.
    #[test]
    fn cancelling_mid_flight_does_not_duplicate_the_rail() {
        let mut screen = Screen::new();
        screen.set_activity_detail(ActivityDetail::Compact);
        screen.on_tool_started("t-1".to_string(), "read_file".to_string(), "{}".to_string());
        screen.on_tool_started("t-2".to_string(), "read_file".to_string(), "{}".to_string());

        screen.begin_cancel();
        screen.on_tool_result(
            "t-1",
            "read_file".to_string(),
            "ok".to_string(),
            ToolStatus::Ok,
        );
        screen.on_tool_result(
            "t-2",
            "read_file".to_string(),
            "ok".to_string(),
            ToolStatus::Ok,
        );

        assert_one_row_per_call(&screen, &["t-1", "t-2"]);
    }

    /// The live-overflow cement fires whenever the rail outgrows the viewport,
    /// and on a short terminal it fires repeatedly within one turn. Each firing
    /// used to cement the unresolved rail and re-arm the re-push, which is how
    /// a single call reached three copies.
    #[test]
    fn repeated_overflow_cement_does_not_triplicate_the_rail() {
        let mut screen = Screen::new();
        screen.set_activity_detail(ActivityDetail::Compact);
        screen.on_tool_started("t-1".to_string(), "read_file".to_string(), "{}".to_string());

        // Two overflow transitions while the call is still in flight.
        screen.cement_live_prefix();
        screen.cement_live_prefix();
        screen.on_tool_result(
            "t-1",
            "read_file".to_string(),
            "ok".to_string(),
            ToolStatus::Ok,
        );

        assert_one_row_per_call(&screen, &["t-1"]);
    }

    /// An approval arriving mid-stream overwrote the live region outright,
    /// dropping a partial answer that had never reached scrollback.
    #[test]
    fn an_approval_cements_the_partial_answer_it_interrupts() {
        let mut screen = Screen::new();
        screen.on_text_chunk("partial answer".to_string());
        screen.on_event(AgentEvent::ApprovalRequested {
            request_id: "r-1".to_string(),
            calls: Vec::new(),
        });

        assert!(
            screen
                .cemented()
                .iter()
                .any(|item| item.content == LiveContent::Markdown("partial answer".to_string())),
            "the interrupted answer should be cemented, not dropped: {:?}",
            screen.transcript().cemented()
        );
    }

    /// Cement is appended to scrollback and never revised, so the overflow
    /// transition may only cut streamed markdown where both halves still render
    /// as they did. Regression: cutting at the byte the stream happened to
    /// reach severed words mid-token and split tables and lists, which the
    /// markdown renderer then re-rendered with duplicated headers and restarted
    /// numbering.
    #[test]
    fn markdown_only_cements_at_a_paragraph_boundary() {
        // The cut lands where the following content begins, so each side is a
        // whole document; `find` states that rather than a hand-counted offset.
        let at = |text: &str, resumes: &str| {
            assert_eq!(
                paragraph_boundary(text),
                Some(text.find(resumes).unwrap()),
                "{text:?} should cut where {resumes:?} begins"
            );
        };
        // A blank line between two paragraphs is a boundary.
        at("one\n\ntwo\n", "two");
        // The last such boundary wins, keeping the live tail short.
        at("a\n\nb\n\nc\n", "c\n");
        // Nothing safe to cut: no blank line at all, or only a trailing one
        // whose following content the stream has not produced yet.
        assert_eq!(paragraph_boundary("still streaming"), None);
        assert_eq!(paragraph_boundary("done\n\n"), None);

        // A blank line inside a fence is code, not a boundary.
        assert_eq!(
            paragraph_boundary("```rust\nlet a = 1;\n\nlet b = 2;\n"),
            None
        );
        // Once the fence closes, the blank line after it is a boundary.
        at("```rust\nlet a = 1;\n\nlet b = 2;\n```\n\nafter\n", "after");

        // A table has no interior blank line, so it is never cut apart.
        let table = "| a | b |\n|---|---|\n| 1 | 2 |\n";
        assert_eq!(paragraph_boundary(table), None);

        // A blank line before a list item may be separating one loose list.
        assert_eq!(paragraph_boundary("intro\n\n1. first\n\n2. second\n"), None);
        assert_eq!(paragraph_boundary("intro\n\n- first\n\n- second\n"), None);
        // A decimal in prose is not a list item.
        at("intro\n\ne.g. a value\n", "e.g.");
    }

    #[test]
    fn overflow_cements_the_settled_prefix_and_keeps_the_rest_live() {
        let mut screen = Screen::new();
        screen.on_text_chunk("settled paragraph\n\n| a | b |\n|---|---|\n| 1 |".to_string());
        screen.cement_live_prefix();

        // The complete paragraph cements; the half-built table stays live.
        match screen.transcript().cemented() {
            [item] => assert_eq!(
                item.content,
                LiveContent::Markdown("settled paragraph\n\n".to_string())
            ),
            other => panic!("expected one cemented block, got {other:?}"),
        }
        assert_eq!(
            screen.transcript().live(),
            &LiveContent::Markdown("| a | b |\n|---|---|\n| 1 |".to_string())
        );

        // With nothing safe to cut, cementing is declined rather than forced —
        // the viewport clips instead of corrupting scrollback.
        let before = screen.transcript().cemented().len();
        screen.cement_live_prefix();
        assert_eq!(screen.transcript().cemented().len(), before);
        assert_eq!(
            screen.transcript().live(),
            &LiveContent::Markdown("| a | b |\n|---|---|\n| 1 |".to_string())
        );
    }

    /// A resumed transcript must pair each stored tool result back with the
    /// call that produced it — they are separate rows, and the name/arguments
    /// live only on the assistant message that issued the call.
    #[test]
    fn restoring_rebuilds_tool_calls_from_their_dispatch() {
        use pluto_engine::history::{Message as StoredMessage, Role};
        use pluto_engine::providers::{ToolCall, ToolCallId};

        let stored = vec![
            StoredMessage {
                role: Role::User,
                content: "find it".into(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            },
            StoredMessage {
                role: Role::Assistant,
                content: "  ".into(),
                tool_call_id: None,
                tool_calls: vec![ToolCall {
                    id: ToolCallId::new("c1".into()),
                    name: "read_file".into(),
                    args: r#"{"absolute_path":"a.rs"}"#.into(),
                }],
                reasoning: None,
                tool_status: None,
            },
            StoredMessage {
                role: Role::Tool,
                content: "file body".into(),
                tool_call_id: Some("c1".into()),
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            },
            StoredMessage {
                role: Role::Assistant,
                content: "Here it is.".into(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            },
        ];

        let mut screen = Screen::new();
        screen.restore(&stored, 50);
        let contents: Vec<&LiveContent> = screen
            .transcript()
            .cemented()
            .iter()
            .map(|item| &item.content)
            .collect();

        // The text-free assistant turn contributes no block of its own; its
        // call surfaces as the result.
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[0], &LiveContent::Echo("find it".into()));
        match contents[1] {
            LiveContent::ToolComplete {
                name, args, output, ..
            } => {
                assert_eq!(name, "read_file");
                assert_eq!(args, r#"{"absolute_path":"a.rs"}"#);
                assert_eq!(output, "file body");
            }
            other => panic!("expected a completed tool, got {other:?}"),
        }
        assert_eq!(contents[2], &LiveContent::Markdown("Here it is.".into()));
    }

    #[test]
    fn restoring_shows_cancelled_tools_and_the_interruption_cause() {
        use pluto_engine::history::{HistoryEntry, InterruptionCause, Message, Role};
        use pluto_engine::providers::{ToolCall, ToolCallId};

        let entries = vec![
            HistoryEntry::Message(Message {
                role: Role::Assistant,
                content: "partial answer".into(),
                tool_call_id: None,
                tool_calls: vec![ToolCall {
                    id: ToolCallId::new("c1".into()),
                    name: "bash".into(),
                    args: "sleep 30".into(),
                }],
                reasoning: Some("partial thought".into()),
                tool_status: None,
            }),
            HistoryEntry::ToolCancelled {
                tool_call_id: ToolCallId::new("c1".into()),
                cause: InterruptionCause::UserCancellation,
            },
            HistoryEntry::TurnInterrupted {
                cause: InterruptionCause::UserCancellation,
            },
        ];
        let mut screen = Screen::new();
        screen.restore_entries(&entries, 50);

        assert!(matches!(
            &screen.transcript().cemented()[2].content,
            LiveContent::ToolComplete { name, status: ToolStatus::Cancelled, .. } if name == "bash"
        ));
        assert_eq!(
            screen.transcript().cemented()[3].content,
            LiveContent::Notice("Interrupted by user".into())
        );
    }

    /// Only the tail is replayed: the model still receives the whole history,
    /// but the terminal must not be buried before the prompt appears.
    #[test]
    fn restoring_keeps_only_the_newest_blocks() {
        use pluto_engine::history::{Message as StoredMessage, Role};
        let stored: Vec<StoredMessage> = (0..30)
            .map(|index| StoredMessage {
                role: Role::User,
                content: format!("turn{index}"),
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            })
            .collect();

        let mut screen = Screen::new();
        screen.restore(&stored, 5);
        assert_eq!(screen.transcript().cemented().len(), 5);
        assert_eq!(
            screen.transcript().cemented()[0].content,
            LiveContent::Echo("turn25".into())
        );
        assert_eq!(
            screen.transcript().cemented()[4].content,
            LiveContent::Echo("turn29".into())
        );
    }

    /// Tool calls run concurrently in the engine, so results arrive interleaved
    /// and out of order. Each must cement against the dispatch it belongs to.
    /// Regression: a single in-flight slot orphaned the first spinner row forever,
    /// cemented the first result under the *second* call's arguments, and
    /// dropped the second result without a trace.
    #[test]
    fn concurrent_tools_pair_each_result_with_its_own_dispatch() {
        let mut screen = Screen::new();
        let started = |id: &str, args: &str| AgentEvent::ToolStarted {
            id: id.to_string(),
            name: "read_file".to_string(),
            args: args.to_string(),
        };
        let finished = |id: &str, output: &str| AgentEvent::ToolResult {
            id: id.to_string(),
            name: "read_file".to_string(),
            output: output.to_string(),
            status: ToolStatus::Ok,
        };

        screen.on_event(started("a", "edit.rs"));
        screen.on_event(started("b", "write.rs"));
        assert_eq!(
            screen.transcript().running().len(),
            2,
            "both calls are in flight"
        );
        assert!(
            screen.transcript().cemented().is_empty(),
            "neither has resolved yet"
        );

        // Resolved in reverse dispatch order, as a slower first call would.
        screen.on_event(finished("b", "WRITE BODY"));
        screen.on_event(finished("a", "EDIT BODY"));

        assert!(
            screen.transcript().running().is_empty(),
            "no dispatch is left dangling"
        );
        let pairs: Vec<(&str, &str)> = screen
            .cemented()
            .iter()
            .map(|item| match &item.content {
                LiveContent::ToolComplete { args, output, .. } => (args.as_str(), output.as_str()),
                other => panic!("expected a completed tool, got {other:?}"),
            })
            .collect();
        assert_eq!(
            pairs,
            vec![("write.rs", "WRITE BODY"), ("edit.rs", "EDIT BODY")],
            "each result carries its own call's arguments, and none was dropped"
        );
    }

    /// A result with no matching dispatch keeps its output rather than being
    /// silently discarded — losing it is worse than showing it bare.
    #[test]
    fn an_unmatched_result_is_still_cemented() {
        let mut screen = Screen::new();
        screen.on_event(AgentEvent::ToolResult {
            id: "ghost".to_string(),
            name: "bash".to_string(),
            output: "orphaned output".to_string(),
            status: ToolStatus::Ok,
        });
        match screen.transcript().cemented() {
            [item] => assert!(
                matches!(&item.content, LiveContent::ToolComplete { name, args, output, .. }
                    if name == "bash" && args.is_empty() && output == "orphaned output"),
                "{:?}",
                item.content
            ),
            other => panic!("expected exactly one cemented item, got {other:?}"),
        }
    }

    #[test]
    fn tool_result_cements_result_and_returns_to_thinking() {
        let mut screen = Screen::new();
        screen.on_event(AgentEvent::ToolStarted {
            id: "1".to_string(),
            name: "bash".to_string(),
            args: "ls".to_string(),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: "1".to_string(),
            name: "bash".to_string(),
            output: "file.txt".to_string(),
            status: ToolStatus::Ok,
        });

        assert_eq!(screen.transcript().cemented().len(), 1);
        assert!(matches!(
            screen.transcript().cemented()[0].content,
            LiveContent::ToolComplete { .. }
        ));
        assert_eq!(
            screen.transcript().live(),
            &LiveContent::Spinner {
                label: "Thinking".to_string(),
                detail: None,
            }
        );
    }

    #[test]
    fn palette_state_is_registry_backed() {
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.push_char_with_registry('/', &registry);
        assert_eq!(screen.palette_candidates_with_registry(&registry).len(), 15);
        // Drill in by name: the grouped root selects the first *available*
        // row, which is not the group this test is about.
        for character in "provider".chars() {
            screen.push_char_with_registry(character, &registry);
        }
        assert!(screen.palette_enter_with_registry(&registry));
        assert_eq!(screen.input_chars(), "/provider ");
        assert_eq!(screen.palette_candidates_with_registry(&registry).len(), 1);
        assert!(screen.palette_left_with_registry(&registry));
        assert_eq!(screen.input_chars(), "/");
    }

    // -----------------------------------------------------------------------
    // Tool expansion uses truncation plus append-only expansion. Expansion
    // cements a new ToolExpanded item and never mutates
    // the truncated ToolComplete original.
    // -----------------------------------------------------------------------

    /// A tool output exactly one line over the truncation budget.
    fn long_tool_output(tag: &str) -> String {
        (0..=MAX_TOOL_BODY_LINES)
            .map(|i| format!("{tag} {i}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn truncated_tool(id: u64, output: &str) -> CementedItem {
        CementedItem::new(
            id,
            LiveContent::ToolComplete {
                name: "bash".to_string(),
                args: "long".to_string(),
                output: output.to_string(),
                status: ToolStatus::Ok,
            },
        )
    }

    #[test]
    fn expand_latest_returns_false_when_nothing_truncated() {
        let mut screen = Screen::new();
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_tool(1, "short\noutput"));
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_tool(2, "also short"));
        assert!(!screen.expand_latest());
        assert_eq!(
            screen.transcript().cemented().len(),
            2,
            "no-op must not cement"
        );
    }

    #[test]
    fn expand_latest_cements_the_most_recent_truncated_tool() {
        let mut screen = Screen::new();
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_tool(1, &long_tool_output("first")));
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_tool(2, &long_tool_output("second")));
        assert!(screen.expand_latest());
        assert_eq!(screen.transcript().cemented().len(), 3);
        match &screen.transcript().cemented()[2].content {
            LiveContent::ToolExpanded { name, output, .. } => {
                assert_eq!(name, "bash");
                assert_eq!(output, &long_tool_output("second"));
            }
            other => panic!("expected ToolExpanded, got {other:?}"),
        }
    }

    /// The meter's denominator comes from outside the model, so it defends
    /// itself: zero would report every session as full.
    #[test]
    fn context_limit_ignores_a_zero_window() {
        let mut screen = Screen::new();
        screen.set_context_limit(128_000);
        assert_eq!(screen.context_limit, 128_000);
        screen.set_context_limit(0);
        assert_eq!(screen.context_limit, 128_000);
    }

    /// ctrl+o reaches thinking too: a reasoning block the 3-row window clips
    /// expands to its full text, once, and short thoughts are never offered.
    #[test]
    fn expand_latest_expands_clipped_reasoning_once() {
        let long = (1..=9)
            .map(|n| format!("thought line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut screen = Screen::new();
        screen
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(1, LiveContent::Reasoning("brief".into())));
        screen
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(
                2,
                LiveContent::Reasoning(long.clone().into()),
            ));

        assert!(screen.expand_latest());
        assert_eq!(
            screen.transcript().cemented().last().unwrap().content,
            LiveContent::ReasoningExpanded(long)
        );

        // The short block is not clippable, so there is nothing left to expand.
        assert!(!screen.expand_latest());
        assert_eq!(screen.transcript().cemented().len(), 3);
    }

    /// One key, one ordering: the newest clipped block wins whether it is a
    /// tool or a thought, and repeats walk backwards.
    #[test]
    fn expand_latest_interleaves_tools_and_reasoning() {
        let long = "reasoning ".repeat(60);
        let mut screen = Screen::new();
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_tool(1, &long_tool_output("older")));
        screen
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(
                2,
                LiveContent::Reasoning(long.clone().into()),
            ));

        assert!(screen.expand_latest());
        assert_eq!(
            screen.transcript().cemented().last().unwrap().content,
            LiveContent::ReasoningExpanded(long)
        );

        assert!(screen.expand_latest());
        assert!(matches!(
            &screen.transcript().cemented().last().unwrap().content,
            LiveContent::ToolExpanded { .. }
        ));

        assert!(!screen.expand_latest());
    }

    #[test]
    fn expand_tool_picks_the_nth_truncated_tool() {
        let mut screen = Screen::new();
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_tool(1, &long_tool_output("first")));
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_tool(2, "small"));
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_tool(3, &long_tool_output("third")));

        // n is 1-based in chronological order: #2 skips the small tool.
        assert!(screen.expand_tool(2));
        assert_eq!(screen.transcript().cemented().len(), 4);
        match &screen.transcript().cemented()[3].content {
            LiveContent::ToolExpanded { output, .. } => {
                assert_eq!(output, &long_tool_output("third"));
            }
            other => panic!("expected ToolExpanded, got {other:?}"),
        }

        // n == 0 and out-of-range ordinals are silent no-ops.
        assert!(!screen.expand_tool(0));
        assert!(!screen.expand_tool(9));
        assert_eq!(screen.transcript().cemented().len(), 4);
    }

    #[test]
    fn expansion_uses_normal_cement_ids() {
        let mut screen = Screen::new();
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_tool(1, &long_tool_output("tag")));
        let base = screen.transcript().next_cement_id();
        assert!(screen.expand_latest());
        assert_eq!(screen.transcript().cemented().last().unwrap().id, base);
        assert_eq!(screen.transcript().next_cement_id(), base + 1);
    }

    #[test]
    fn expand_latest_cycles_to_older_tools_on_repeat() {
        let mut screen = Screen::new();
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_tool(1, &long_tool_output("first")));
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_tool(2, &long_tool_output("second")));
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_tool(3, &long_tool_output("third")));

        // Repeated ctrl+o expands newest → older → oldest, never duplicating.
        assert!(screen.expand_latest());
        assert!(matches!(
            &screen.transcript().cemented()[3].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("third")
        ));
        assert!(screen.expand_latest());
        assert!(matches!(
            &screen.transcript().cemented()[4].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("second")
        ));
        assert!(screen.expand_latest());
        assert!(matches!(
            &screen.transcript().cemented()[5].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("first")
        ));

        // All three expanded: further ctrl+o is a silent no-op.
        assert!(!screen.expand_latest());
        assert_eq!(screen.transcript().cemented().len(), 6);
    }

    #[test]
    fn explicit_expand_is_unconditional_but_records_the_id() {
        let mut screen = Screen::new();
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_tool(1, &long_tool_output("first")));
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_tool(2, &long_tool_output("second")));

        // Explicit /expand 1 twice appends twice — explicit is explicit.
        assert!(screen.expand_tool(1));
        assert!(screen.expand_tool(1));
        assert_eq!(screen.transcript().cemented().len(), 4);
        assert!(matches!(
            &screen.transcript().cemented()[2].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("first")
        ));
        assert!(matches!(
            &screen.transcript().cemented()[3].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("first")
        ));

        // The recorded ids make ctrl+o pick the never-expanded tool.
        assert!(screen.expand_latest());
        assert!(matches!(
            &screen.transcript().cemented()[4].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("second")
        ));
        assert!(!screen.expand_latest());
        assert_eq!(screen.transcript().cemented().len(), 5);
    }

    // --- Tool batch hold/flush/grouping ---

    use super::{LiveToolRow, ToolGroupMember};
    use pluto_engine::agent::ToolBatchCall;

    /// Announce a batch of `count` calls to `name` and start every call with
    /// identifying args, returning the ids in dispatch order.
    fn dispatch_batch(screen: &mut Screen, name: &str, count: usize) -> Vec<String> {
        let ids: Vec<String> = (0..count).map(|index| format!("batch-{index}")).collect();
        screen.on_event(AgentEvent::ToolBatch {
            calls: ids
                .iter()
                .map(|id| ToolBatchCall {
                    id: id.clone(),
                    name: name.to_string(),
                })
                .collect(),
        });
        for (index, id) in ids.iter().enumerate() {
            screen.on_event(AgentEvent::ToolStarted {
                id: id.clone(),
                name: name.to_string(),
                args: format!("{{\"path\": \"src/file_{index}.rs\"}}"),
            });
        }
        ids
    }

    fn resolve(screen: &mut Screen, id: &str, name: &str, status: ToolStatus) {
        screen.on_event(AgentEvent::ToolResult {
            id: id.to_string(),
            name: name.to_string(),
            output: format!("output of {id}"),
            status,
        });
    }

    /// A lone call keeps the immediate cement path: it has no batch-mates to be
    /// railed with, so holding it would cost immediacy for nothing.
    #[test]
    fn a_single_call_batch_does_not_hold_its_result() {
        let mut screen = Screen::new();
        let ids = dispatch_batch(&mut screen, "read_file", 1);

        resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
        assert!(!screen.transcript().has_held_results());
        assert_eq!(screen.transcript().cemented().len(), 1);
        assert!(matches!(
            screen.transcript().cemented()[0].content,
            LiveContent::ToolComplete { .. }
        ));
        assert_eq!(
            screen.transcript().cemented()[0].rail,
            None,
            "one block needs no rail"
        );
    }

    /// A pair is below the collapse threshold but still a turn: it is held so
    /// both rows can be written under one rail, which is only knowable once the
    /// roster has closed.
    #[test]
    fn a_pair_is_held_and_cements_under_one_rail() {
        let mut screen = Screen::new();
        let ids = dispatch_batch(&mut screen, "read_file", 2);

        resolve(&mut screen, &ids[1], "read_file", ToolStatus::Ok);
        assert!(screen.transcript().has_held_results());
        assert!(
            screen.transcript().cemented().is_empty(),
            "the roster is still open"
        );

        resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
        assert!(!screen.transcript().has_held_results());
        let rails: Vec<Option<Rail>> = screen
            .transcript()
            .cemented()
            .iter()
            .map(|item| item.rail)
            .collect();
        assert_eq!(
            rails,
            vec![Some(Rail::Opening { calls: 2 }), Some(Rail::Closing)]
        );
    }

    /// Rail positions count *calls*, and a turn that collapsed to one block is
    /// already a single visual unit, so it gets no rail at all.
    #[test]
    fn rail_positions_span_the_blocks_a_turn_cemented() {
        let mut screen = Screen::new();
        let ids = dispatch_batch(&mut screen, "read_file", 3);
        for id in &ids {
            resolve(&mut screen, id, "read_file", ToolStatus::Ok);
        }
        assert_eq!(
            screen.transcript().cemented().len(),
            1,
            "three reads collapse into one"
        );
        assert_eq!(screen.transcript().cemented()[0].rail, None);

        // The same three calls, one of them failed: three blocks, one rail, and
        // the header still counts the three calls that were dispatched.
        let mut screen = Screen::new();
        let ids = dispatch_batch(&mut screen, "read_file", 3);
        resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
        resolve(&mut screen, &ids[1], "read_file", ToolStatus::Err);
        resolve(&mut screen, &ids[2], "read_file", ToolStatus::Ok);
        let rails: Vec<Option<Rail>> = screen
            .transcript()
            .cemented()
            .iter()
            .map(|item| item.rail)
            .collect();
        assert_eq!(
            rails,
            vec![
                Some(Rail::Opening { calls: 3 }),
                Some(Rail::Inside),
                Some(Rail::Closing),
            ]
        );
    }

    /// Three or more calls to a groupable tool hold their results until the
    /// roster completes, then cement as one group — in dispatch order even
    /// though they finished out of order.
    #[test]
    fn groupable_batch_flushes_to_one_group_in_dispatch_order() {
        let mut screen = Screen::new();
        let ids = dispatch_batch(&mut screen, "read_file", 4);

        resolve(&mut screen, &ids[2], "read_file", ToolStatus::Ok);
        resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
        // Held, not cemented: a group cannot be assembled from rows already
        // written to scrollback.
        assert!(screen.transcript().has_held_results());
        assert!(screen.transcript().cemented().is_empty());

        resolve(&mut screen, &ids[3], "read_file", ToolStatus::Ok);
        resolve(&mut screen, &ids[1], "read_file", ToolStatus::Ok);
        assert!(!screen.transcript().has_held_results());
        assert_eq!(screen.transcript().cemented().len(), 1);
        match &screen.transcript().cemented()[0].content {
            LiveContent::ToolGroup { name, members } => {
                assert_eq!(name, "read_file");
                let targets: Vec<&str> =
                    members.iter().map(|member| member.args.as_str()).collect();
                assert_eq!(
                    targets,
                    [
                        "{\"path\": \"src/file_0.rs\"}",
                        "{\"path\": \"src/file_1.rs\"}",
                        "{\"path\": \"src/file_2.rs\"}",
                        "{\"path\": \"src/file_3.rs\"}",
                    ]
                );
            }
            other => panic!("expected ToolGroup, got {other:?}"),
        }
    }

    /// A failed call breaks the collapse: its batch-mates cement as ordinary
    /// rows and the failure keeps its own row — nothing hides behind a group.
    #[test]
    fn a_failure_in_the_batch_prevents_grouping() {
        let mut screen = Screen::new();
        let ids = dispatch_batch(&mut screen, "read_file", 3);

        resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
        resolve(&mut screen, &ids[1], "read_file", ToolStatus::Err);
        resolve(&mut screen, &ids[2], "read_file", ToolStatus::Ok);

        assert_eq!(screen.transcript().cemented().len(), 3);
        for (index, item) in screen.transcript().cemented().iter().enumerate() {
            match &item.content {
                LiveContent::ToolComplete { name, status, .. } => {
                    assert_eq!(name, "read_file");
                    let expected = if index == 1 {
                        ToolStatus::Err
                    } else {
                        ToolStatus::Ok
                    };
                    assert_eq!(*status, expected);
                }
                other => panic!("expected ToolComplete, got {other:?}"),
            }
        }
    }

    /// A mixed batch cements the group where its first member was dispatched;
    /// non-groupable calls keep their own rows around it.
    #[test]
    fn mixed_batch_groups_only_the_groupable_calls() {
        let mut screen = Screen::new();
        let read_ids: Vec<String> = (0..3).map(|index| format!("read-{index}")).collect();
        let bash_id = "bash-0".to_string();
        screen.on_event(AgentEvent::ToolBatch {
            calls: [
                read_ids
                    .iter()
                    .map(|id| ToolBatchCall {
                        id: id.clone(),
                        name: "read_file".to_string(),
                    })
                    .collect::<Vec<_>>(),
                vec![ToolBatchCall {
                    id: bash_id.clone(),
                    name: "bash".to_string(),
                }],
            ]
            .concat(),
        });
        for (index, id) in read_ids.iter().enumerate() {
            screen.on_event(AgentEvent::ToolStarted {
                id: id.clone(),
                name: "read_file".to_string(),
                args: format!("{{\"path\": \"src/file_{index}.rs\"}}"),
            });
        }
        screen.on_event(AgentEvent::ToolStarted {
            id: bash_id.clone(),
            name: "bash".to_string(),
            args: "cargo test".to_string(),
        });

        resolve(&mut screen, &bash_id, "bash", ToolStatus::Ok);
        for id in &read_ids {
            resolve(&mut screen, id, "read_file", ToolStatus::Ok);
        }

        assert_eq!(screen.transcript().cemented().len(), 2);
        assert!(matches!(
            screen.transcript().cemented()[0].content,
            LiveContent::ToolGroup { .. }
        ));
        match &screen.transcript().cemented()[1].content {
            LiveContent::ToolComplete { name, .. } => assert_eq!(name, "bash"),
            other => panic!("expected ToolComplete, got {other:?}"),
        }
    }

    /// Mid-batch the live region shows one collapsed row for the groupable
    /// calls, and settling a call does not tick the count down.
    #[test]
    fn live_rows_collapse_and_do_not_tick_down_as_results_land() {
        let mut screen = Screen::new();
        let ids = dispatch_batch(&mut screen, "read_file", 5);

        assert_eq!(
            screen.live_tool_rows(),
            vec![LiveToolRow::Group {
                name: "read_file".to_string(),
                count: 5,
            }]
        );

        resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
        resolve(&mut screen, &ids[1], "read_file", ToolStatus::Ok);
        assert_eq!(
            screen.live_tool_rows(),
            vec![LiveToolRow::Group {
                name: "read_file".to_string(),
                count: 5,
            }]
        );
    }

    /// Below the collapse threshold the live region shows one row per call.
    #[test]
    fn live_rows_below_threshold_stay_individual() {
        let mut screen = Screen::new();
        dispatch_batch(&mut screen, "read_file", 2);

        let rows = screen.live_tool_rows();
        assert_eq!(rows.len(), 2);
        assert!(matches!(rows[0], LiveToolRow::Individual { .. }));
    }

    /// A turn that ends with the roster incomplete must still cement the held
    /// results — completed work is never dropped.
    #[test]
    fn turn_complete_with_an_open_roster_cements_held_results() {
        let mut screen = Screen::new();
        let ids = dispatch_batch(&mut screen, "read_file", 4);

        resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
        resolve(&mut screen, &ids[1], "read_file", ToolStatus::Ok);
        screen.on_event(AgentEvent::PromptTurnComplete {
            response: String::new(),
        });

        assert!(!screen.transcript().has_held_results());
        // The roster never closed, so the held results cement individually —
        // a partial batch cannot form a truthful group.
        assert_eq!(screen.transcript().cemented().len(), 2);
        assert!(
            screen
                .cemented()
                .iter()
                .all(|item| matches!(item.content, LiveContent::ToolComplete { .. }))
        );
    }

    /// Cancel flushes held results the same way and records why the turn ended.
    #[test]
    fn cancel_cements_held_results() {
        let mut screen = Screen::new();
        let ids = dispatch_batch(&mut screen, "read_file", 3);

        resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
        screen.cancel();

        assert!(!screen.transcript().has_held_results());
        assert_eq!(screen.transcript().cemented().len(), 2);
        assert!(matches!(
            screen.transcript().cemented()[0].content,
            LiveContent::ToolComplete { .. }
        ));
        assert_eq!(
            screen.transcript().cemented()[1].content,
            LiveContent::Notice("Interrupted by user".to_string())
        );
    }

    /// Expanding a group cements a `ToolGroupExpanded` holding every member's
    /// full output, and the group participates in ordinal selection.
    #[test]
    fn expand_latest_expands_a_group() {
        let mut screen = Screen::new();
        let ids = dispatch_batch(&mut screen, "read_file", 3);
        for id in &ids {
            resolve(&mut screen, id, "read_file", ToolStatus::Ok);
        }
        assert_eq!(screen.transcript().cemented().len(), 1);

        assert!(screen.expand_tool(1));
        assert_eq!(screen.transcript().cemented().len(), 2);
        match &screen.transcript().cemented()[1].content {
            LiveContent::ToolGroupExpanded { name, members } => {
                assert_eq!(name, "read_file");
                assert_eq!(members.len(), 3);
                assert_eq!(
                    members[0],
                    ToolGroupMember {
                        args: "{\"path\": \"src/file_0.rs\"}".to_string(),
                        output: "output of batch-0".to_string(),
                    }
                );
            }
            other => panic!("expected ToolGroupExpanded, got {other:?}"),
        }

        // The group is recorded as expanded; nothing else is clipped.
        assert!(!screen.expand_latest());
    }

    #[test]
    fn compact_activity_spans_sequential_calls_and_cements_at_prose() {
        let mut screen = Screen::new();
        screen.set_activity_detail(ActivityDetail::Compact);
        screen.on_reasoning_chunk("private thought".into());
        screen.on_tool_started("read".into(), "read_file".into(), "a.rs".into());
        screen.on_tool_result(
            "read",
            "read_file".into(),
            "contents".into(),
            ToolStatus::Ok,
        );
        screen.on_tool_started("shell".into(), "bash".into(), "cargo test".into());
        screen.on_tool_result("shell", "bash".into(), "passed".into(), ToolStatus::Ok);

        assert!(matches!(
            screen.transcript().live(),
            LiveContent::Activity(_)
        ));
        assert_eq!(screen.transcript().cemented().len(), 0);

        screen.on_text_chunk("The answer is ready.".into());
        assert!(matches!(
            screen.transcript().cemented()[0].content,
            LiveContent::ActivityReceipt(_)
        ));
        assert!(matches!(
            screen.transcript().live(),
            LiveContent::Markdown(_)
        ));
        screen.on_text_chunk(" More detail follows.".into());
        assert!(matches!(
            &screen.transcript().live(),
            LiveContent::Markdown(text) if text == "The answer is ready. More detail follows."
        ));
        assert_eq!(screen.transcript().cemented().len(), 1);
        assert!(screen.expand_latest());
        assert!(matches!(
            screen.transcript().cemented()[1].content,
            LiveContent::ActivityExpanded(_)
        ));
    }

    #[test]
    fn compact_activity_keeps_full_reasoning_until_expansion() {
        let mut screen = Screen::new();
        screen.set_activity_detail(ActivityDetail::Compact);
        screen.on_reasoning_chunk("do not show this automatically".into());
        assert!(matches!(
            screen.transcript().live(),
            LiveContent::Activity(_)
        ));
        screen.on_prompt_turn_complete();
        assert!(matches!(
            screen.transcript().cemented()[0].content,
            LiveContent::ActivityReceipt(_)
        ));
        assert!(screen.expand_latest());
        assert!(matches!(
            screen.transcript().cemented()[1].content,
            LiveContent::ActivityExpanded(_)
        ));
    }

    fn plan_output(content: &str, status: &str) -> String {
        serde_json::json!({
            "items": [{"content": content, "status": status}],
            "done": usize::from(status == "done"),
            "total": 1
        })
        .to_string()
    }

    #[test]
    fn successful_plan_result_settles_hidden_call_and_updates_panel() {
        let mut screen = Screen::new();
        screen.on_tool_started("plan".into(), "update_plan".into(), "{}".into());
        screen.on_tool_result(
            "plan",
            "update_plan".into(),
            plan_output("implement", "in_progress"),
            ToolStatus::Ok,
        );

        assert_eq!(screen.live_tool_count(), 0);
        assert_eq!(
            screen.task_list().unwrap().report().items[0].content,
            "implement"
        );
        screen.on_prompt_turn_complete();
        assert!(screen.transcript().cemented().is_empty());
        assert!(screen.task_list().unwrap().is_live());
    }

    #[test]
    fn failed_plan_update_preserves_previous_revision_and_remains_visible() {
        let mut screen = Screen::new();
        screen.on_tool_started("first".into(), "update_plan".into(), "{}".into());
        screen.on_tool_result(
            "first",
            "update_plan".into(),
            plan_output("original", "in_progress"),
            ToolStatus::Ok,
        );
        screen.on_tool_started("failed".into(), "update_plan".into(), "{}".into());
        screen.on_tool_result(
            "failed",
            "update_plan".into(),
            "invalid status".into(),
            ToolStatus::Err,
        );

        assert_eq!(
            screen.task_list().unwrap().report().items[0].content,
            "original"
        );
        assert!(screen.transcript().cemented().iter().any(|item| matches!(
            &item.content,
            LiveContent::ToolComplete { name, status: ToolStatus::Err, .. }
                if name == "update_plan"
        )));
    }

    #[test]
    fn completed_plan_cements_once_and_goes_dark() {
        let mut screen = Screen::new();
        screen.on_tool_started("plan".into(), "update_plan".into(), "{}".into());
        screen.on_tool_result(
            "plan",
            "update_plan".into(),
            plan_output("finish", "done"),
            ToolStatus::Ok,
        );

        assert!(!screen.task_list().unwrap().is_live());
        assert_eq!(screen.transcript().cemented().len(), 1);
        screen.cement_task_list();
        assert_eq!(screen.transcript().cemented().len(), 1);
    }

    #[test]
    fn steer_changes_plan_only_after_the_following_successful_update() {
        let mut screen = Screen::new();
        screen.on_tool_started("first".into(), "update_plan".into(), "{}".into());
        screen.on_tool_result(
            "first",
            "update_plan".into(),
            plan_output("original", "in_progress"),
            ToolStatus::Ok,
        );
        screen.input = "change direction".into();
        let steer = screen.submit_steer().expect("busy turn accepts steer");

        screen.on_event(AgentEvent::SteerQueued {
            id: steer.id.clone(),
        });
        assert_eq!(
            screen.task_list().unwrap().report().items[0].content,
            "original"
        );
        screen.on_event(AgentEvent::SteerApplied { id: steer.id });
        assert_eq!(
            screen.task_list().unwrap().report().items[0].content,
            "original"
        );

        screen.on_tool_started("second".into(), "update_plan".into(), "{}".into());
        screen.on_tool_result(
            "second",
            "update_plan".into(),
            plan_output("revised", "in_progress"),
            ToolStatus::Ok,
        );
        assert_eq!(
            screen.task_list().unwrap().report().items[0].content,
            "revised"
        );
        assert!(screen.transcript().cemented().iter().all(|item| !matches!(
            &item.content,
            LiveContent::ToolComplete { name, .. } if name == "update_plan"
        )));
    }

    /// Hidden from dispatch, not shown and then withdrawn. A row that appears
    /// for the fraction of a second the call takes and then vanishes is the
    /// flicker this design exists to avoid.
    #[test]
    fn a_pending_plan_call_is_hidden_before_its_result_arrives() {
        let mut screen = Screen::new();
        screen.set_activity_detail(ActivityDetail::Compact);
        screen.on_tool_started("plan".into(), "update_plan".into(), "{}".into());

        let LiveContent::Activity(activity) = screen.transcript().live() else {
            panic!("expected a live activity rail");
        };
        assert_eq!(activity.calls.len(), 1, "the call is tracked");
        assert!(
            !activity.calls[0].is_rail_visible(),
            "a pending plan call must not render a row"
        );
        assert!(
            !activity.has_content(),
            "a rail holding only hidden calls has nothing to show"
        );
    }

    /// An empty list retires the revision that preceded it: the plan is gone,
    /// so the panel goes dark, and the transcript keeps the last state it held.
    #[test]
    fn clearing_the_plan_cements_the_previous_revision_exactly_once() {
        let mut screen = Screen::new();
        screen.on_tool_started("first".into(), "update_plan".into(), "{}".into());
        screen.on_tool_result(
            "first",
            "update_plan".into(),
            plan_output("outstanding", "in_progress"),
            ToolStatus::Ok,
        );
        assert!(screen.transcript().cemented().is_empty());

        screen.on_tool_started("clear".into(), "update_plan".into(), "{}".into());
        screen.on_tool_result(
            "clear",
            "update_plan".into(),
            serde_json::json!({"items": [], "done": 0, "total": 0}).to_string(),
            ToolStatus::Ok,
        );

        assert!(screen.task_list().is_none(), "the panel goes dark");
        let cemented: Vec<_> = screen
            .transcript()
            .cemented()
            .iter()
            .filter(|item| {
                matches!(&item.content, LiveContent::ToolComplete { name, .. } if name == "update_plan")
            })
            .collect();
        assert_eq!(cemented.len(), 1, "exactly one revision was retired");
        match &cemented[0].content {
            LiveContent::ToolComplete { output, .. } => {
                assert!(output.contains("outstanding"), "{output}");
            }
            other => panic!("expected a cemented plan, got {other:?}"),
        }

        // A second exit has nothing left to retire.
        screen.cement_task_list_on_exit();
        assert_eq!(
            screen
                .transcript()
                .cemented()
                .iter()
                .filter(|item| matches!(
                    &item.content,
                    LiveContent::ToolComplete { name, .. } if name == "update_plan"
                ))
                .count(),
            1
        );
    }

    /// `apply_steer` calls `settle_and_cement`, so it is a cement point the
    /// calls themselves did not trigger — the likeliest place for an empty
    /// `╭─ ╰─` frame to slip through when every call in the turn was hidden.
    #[test]
    fn a_steer_after_a_hidden_only_turn_cements_its_echo_and_no_empty_frame() {
        let mut screen = Screen::new();
        screen.set_activity_detail(ActivityDetail::Compact);
        screen.input = "start".into();
        screen.submit_input();
        screen.on_tool_started("plan".into(), "update_plan".into(), "{}".into());
        screen.on_tool_result(
            "plan",
            "update_plan".into(),
            plan_output("still going", "in_progress"),
            ToolStatus::Ok,
        );

        screen.input = "change direction".into();
        let steer = screen.submit_steer().expect("busy turn accepts steer");
        screen.on_event(AgentEvent::SteerApplied { id: steer.id });

        let echoes = screen
            .transcript()
            .cemented()
            .iter()
            .filter(|item| matches!(&item.content, LiveContent::Echo(text) if text == "change direction"))
            .count();
        assert_eq!(echoes, 1, "the steer's echo is cemented");
        assert!(
            screen.transcript().cemented().iter().all(|item| !matches!(
                &item.content,
                LiveContent::ActivityReceipt(_) | LiveContent::Activity(_)
            )),
            "a turn of hidden-only calls cements no receipt: {:?}",
            screen.transcript().cemented()
        );
        assert!(
            screen
                .task_list()
                .is_some_and(crate::ui::task_list::TaskListState::is_live),
            "the panel is untouched by the steer"
        );
    }

    #[test]
    fn verbose_batch_settles_hidden_plan_without_cementing_it() {
        let mut screen = Screen::new();
        screen.on_event(AgentEvent::ToolBatch {
            calls: vec![
                pluto_engine::agent::ToolBatchCall {
                    id: "plan".into(),
                    name: "update_plan".into(),
                },
                pluto_engine::agent::ToolBatchCall {
                    id: "read".into(),
                    name: "read_file".into(),
                },
            ],
        });
        screen.on_tool_started("plan".into(), "update_plan".into(), "{}".into());
        screen.on_tool_started("read".into(), "read_file".into(), "file.rs".into());
        screen.on_tool_result(
            "plan",
            "update_plan".into(),
            plan_output("continue", "in_progress"),
            ToolStatus::Ok,
        );
        screen.on_tool_result(
            "read",
            "read_file".into(),
            "contents".into(),
            ToolStatus::Ok,
        );

        assert_eq!(screen.live_tool_count(), 0);
        assert!(screen.transcript().cemented().iter().all(|item| !matches!(
            &item.content,
            LiveContent::ToolComplete { name, .. } if name == "update_plan"
        )));
        assert!(screen.transcript().cemented().iter().any(|item| matches!(
            &item.content,
            LiveContent::ToolComplete { name, .. } if name == "read_file"
        )));
    }
}
