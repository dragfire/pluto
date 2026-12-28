//! The transcript: everything the session has said, and everything it is
//! saying right now.
//!
//! Two regions with different physics. `cemented` is terminal scrollback —
//! appended once, emitted once, never revised, because the terminal owns those
//! rows the moment they scroll off. `live` is the in-progress region, redrawn
//! freely until it settles. Every field here exists to police the crossing
//! between them: `railed` so a call cannot be rendered twice on its way over,
//! `batch` and `settled` so a group of calls crosses in dispatch order rather
//! than resolution order, `next_cement_id` and `expanded_items` so a clipped
//! item can be given exactly one expansion companion afterwards.
//!
//! These nine fields, plus `activity_detail`, were ten of the forty-two on
//! `Screen`. `activity_detail` belongs with them because it is a policy the
//! transcript *applies* — every streamed chunk branches on it to decide what
//! `live` becomes — rather than a neighbouring setting the transcript reads.
//!
//! What deliberately stayed on `Screen`: `busy` and `modals`. They genuinely
//! change together with the live region at every turn boundary, but that
//! coupling is better as an explicit call next to `self.busy = …` than as two
//! fields sharing a `self`.

pub mod content;
pub(crate) mod policy;
pub(crate) mod replay;
pub(crate) mod reports;

use std::collections::{HashMap, HashSet};

use pluto_engine::agent::{ToolBatchCall, ToolStatus};

pub(crate) use self::content::{
    ActivityCall, ActivityDetail, ActivityState, CementedItem, LiveContent, LiveToolRow,
    PreparingCall, Rail, ReasoningState, RunningTool, SessionHeaderMeta, SettledTool,
    SpinnerDetail, ToolCallPreparation, ToolGroupMember, expansion_of, paragraph_boundary,
};
use self::policy::is_promoted_call;
use super::toolview::GROUP_MIN;
use super::toolview::subagent::{ChildFacts, ChildIndex};

/// How much of a session's work a restored history holds.
#[derive(Debug)]
pub(crate) enum RestoredHistory {
    /// The session has finished; nothing it did is missing.
    Complete,
    /// The session is still running.
    Open {
        /// Every call id with a saved result or cancellation.
        results: HashSet<String>,
        /// The newest entry is an assistant message, so its streamed text and
        /// reasoning were saved.
        assistant_saved: bool,
        /// Saved assistant requests with reasoning since the last user
        /// message, oldest first.
        saved_requests: Vec<SavedRequest>,
    },
}

/// One saved assistant request, as reconciliation needs it.
#[derive(Debug)]
pub(crate) struct SavedRequest {
    /// The ids of the calls it issued.
    pub(crate) calls: Vec<String>,
    pub(crate) reasoning: String,
    /// It saved answer text, which closes the compact rail its reasoning
    /// streamed into.
    pub(crate) answered: bool,
}

/// The transcript's state: cemented scrollback, the live region, and the
/// bookkeeping that governs what may cross between them.
///
/// Fields are private: every transition that touches them is a method here, so
/// there is exactly one place each invariant can be broken. `Screen` composes
/// this type and sequences it against `busy` and the modal stack, but cannot
/// reach past the methods below.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcript {
    /// The in-progress region.
    live: LiveContent,
    /// Terminal scrollback, oldest first. Append-once.
    cemented: Vec<CementedItem>,
    /// Tool calls dispatched and not yet resolved, in dispatch order. Part of
    /// the live region — a running tool cannot be cemented, since cement is
    /// written to terminal scrollback once and never revised.
    running: Vec<RunningTool>,
    /// Every call id that has already been written into an `ActivityState`
    /// during this turn, whether that state is still live or has since been
    /// cemented.
    ///
    /// Cement is appended to terminal scrollback and never revised, so a call
    /// whose row is already cemented cannot be updated in place — and must not
    /// be re-created in a fresh rail either: a re-created row would render the
    /// same call a second time. Membership here is the structural
    /// guard: `on_tool_result` may only push a call this set has never seen.
    railed: HashSet<String>,
    /// Ids of the open batch, or `None` when nothing is being held.
    ///
    /// Set for every batch of two or more calls (see `on_tool_batch`); a lone
    /// call keeps cementing the moment it lands. Holding is what makes grouping
    /// and the turn rail possible, and it is also what reorders cement into
    /// dispatch order.
    batch: Option<HashSet<String>>,
    /// Resolved calls of the open batch, awaiting `flush_batch`.
    settled: Vec<SettledTool>,
    next_tool_seq: u64,
    /// Cement ids of clipped items — truncated tools and clipped reasoning —
    /// that already have an expansion companion (created via `ctrl+o` or
    /// `/expand`). Repeated `ctrl+o` picks the most recent clipped item NOT in
    /// this set, so it walks back through the transcript instead of duplicating
    /// the newest expansion. Explicit `/expand <n>` ignores the set for selection
    /// (explicit is explicit) but still records its target, keeping the
    /// "one companion per tool" rule consistent across both entry points.
    expanded_items: HashSet<u64>,
    next_cement_id: u64,
    /// How much of each tool call the transcript renders.
    activity_detail: ActivityDetail,
    /// The workspace every call in this session resolves against, stamped onto
    /// each activity call so its row can drop the shared prefix. Stamped rather
    /// than read at render time: a restored session's rows belong to the
    /// workspace they were made in, which need not be the one running now.
    workspace_root: Option<std::sync::Arc<std::path::Path>>,
    /// Detail to restore when a completed tool segment returns to the waiting
    /// spinner. It is refreshed by `Screen` at the start of each turn.
    spinner_detail: Option<SpinnerDetail>,
    /// What this session knows about its children, for the subagent rows whose
    /// payloads name a child by id alone.
    ///
    /// `Screen` fills it — the transcript cannot, because child records are
    /// its sibling's state, not its own. Each cemented block then takes a
    /// frozen subset of the children *its* rows name, so a later arrival
    /// cannot rewrite a block already in the terminal's scrollback. The live
    /// region reads this accumulator directly, where changing is correct.
    children: ChildIndex,
}

impl Default for Transcript {
    fn default() -> Self {
        Self {
            live: LiveContent::Empty,
            cemented: Vec::new(),
            running: Vec::new(),
            railed: HashSet::new(),
            batch: None,
            settled: Vec::new(),
            next_tool_seq: 0,
            expanded_items: HashSet::new(),
            // Cement ids start at 1 so that zero is never a valid id: the
            // renderer uses `Option<u64>` for "no preceding item".
            next_cement_id: 1,
            // A bare model is kept verbose for framework/unit compatibility;
            // the product bootstrap applies the persisted compact default
            // before any user-visible event arrives.
            activity_detail: ActivityDetail::Verbose,
            workspace_root: None,
            spinner_detail: None,
            children: ChildIndex::default(),
        }
    }
}

impl Transcript {
    /// Terminal scrollback, oldest first.
    ///
    /// Handed out as a slice, never as `&mut Vec`: cement is append-only and
    /// written to the terminal once, so the only legal producer is
    /// `cement_live`.
    pub(crate) fn cemented(&self) -> &[CementedItem] {
        &self.cemented
    }

    /// Bound the transcript retained for one child actor. Root transcripts
    /// keep their existing history policy; child output is a live attachment
    /// and must not grow with the actor's lifetime.
    pub(crate) fn enforce_child_limits(
        &mut self,
        max_items: usize,
        max_bytes: usize,
        max_live_text_bytes: usize,
    ) -> bool {
        let mut truncated = self.live.truncate_child_text(max_live_text_bytes);
        let per_item_limit = max_live_text_bytes;
        for item in &mut self.cemented {
            if item.content.estimated_bytes() > per_item_limit {
                truncated |= item.content.truncate_child_text(per_item_limit);
            }
        }

        let mut bytes = self.live.estimated_bytes().saturating_add(
            self.cemented
                .iter()
                .map(|item| item.content.estimated_bytes())
                .sum::<usize>(),
        );
        let mut remove = 0;
        while self.cemented.len().saturating_sub(remove) > max_items || bytes > max_bytes {
            let Some(item) = self.cemented.get(remove) else {
                break;
            };
            bytes = bytes.saturating_sub(item.content.estimated_bytes());
            remove += 1;
        }
        if remove > 0 {
            let removed_ids = self.cemented[..remove]
                .iter()
                .map(|item| item.id)
                .collect::<HashSet<_>>();
            self.expanded_items.retain(|id| !removed_ids.contains(id));
            self.cemented.drain(..remove);
            truncated = true;
        }
        truncated
    }

    /// The in-progress region: what the model is currently producing.
    pub fn live(&self) -> &LiveContent {
        &self.live
    }

    /// Choose the clock for the live item. The transcript owns the content
    /// phase; the turn supplies the already-derived clock values so this
    /// reader does not need to know about `Screen`.
    pub(crate) fn live_elapsed(
        &self,
        turn_elapsed: std::time::Duration,
        reasoning_elapsed: std::time::Duration,
    ) -> std::time::Duration {
        match self.live() {
            LiveContent::Reasoning(_) => reasoning_elapsed,
            LiveContent::Activity(activity) if activity.has_reasoning() => reasoning_elapsed,
            _ => turn_elapsed,
        }
    }

    /// Tool calls dispatched and not yet resolved, in dispatch order.
    pub(crate) fn running(&self) -> &[RunningTool] {
        &self.running
    }

    /// How much of each tool call is rendered.
    pub fn activity_detail(&self) -> ActivityDetail {
        self.activity_detail
    }

    /// The id the next cemented item will take. Test-only: production code has
    /// no business predicting an id `cement_railed` has not assigned yet.
    #[cfg(test)]
    pub(crate) fn next_cement_id(&self) -> u64 {
        self.next_cement_id
    }

    /// The workspace calls are stamped with, cloned for the stamp.
    pub(super) fn workspace_root(&self) -> Option<std::sync::Arc<std::path::Path>> {
        self.workspace_root.clone()
    }

    /// Record the workspace every subsequent call is stamped with.
    pub(super) fn set_workspace_root(&mut self, root: std::path::PathBuf) {
        self.workspace_root = Some(std::sync::Arc::from(root.as_path()));
    }

    /// Cement what the live region holds, then put `content` in its place.
    ///
    /// The pair exists as one call because splitting it is the trap: writing
    /// `live` without cementing first discards whatever was streaming, which is
    /// how a partial answer vanished when an approval landed on top of it.
    /// `replace_live` deliberately discards the previous live content, while
    /// also refreshing the cached spinner detail when the replacement is a
    /// spinner so later tool transitions can restore the same provider/model.
    pub(super) fn cement_and_replace_live(&mut self, content: LiveContent) {
        self.cement_live();
        self.replace_live(content);
    }

    /// Settle any open batch, close an open compact reasoning window into its
    /// receipt, and cement what the live region holds — without ending the turn
    /// or deciding what comes next. The callers differ on that last part — an
    /// error puts itself in the live region, a notice and a steer cement one
    /// more item — but none of them may leave a held batch behind, which is the
    /// ordering bug this pair exists to prevent.
    ///
    /// Returns whether the reasoning window closed, so the caller can reset the
    /// clock it owns.
    ///
    /// `reasoning_elapsed` is a parameter rather than something read here
    /// because the clock belongs to the turn — and because taking it is what
    /// makes every cement boundary answer the question. There are five, and
    /// the three that close a turn used to skip it: `cement_live` turns a live
    /// compact activity into an `ActivityReceipt`, so a turn that only ever
    /// reasoned cemented an activity rail captioned with the thought's first
    /// sentence, rather than the `▸ thought for Ns` receipt compact mode
    /// promises — exposing in the transcript the text that mode hides behind
    /// `ctrl+o`.
    #[must_use]
    pub(super) fn settle_and_cement(&mut self, reasoning_elapsed: std::time::Duration) -> bool {
        self.flush_batch();
        // Order is free here, not lucky: `flush_batch` returns early in compact
        // mode and the collapse returns early in every other mode, so the two
        // never act on the same frame.
        let closed = self.collapse_compact_reasoning_to_receipt(reasoning_elapsed);
        self.cement_live();
        closed
    }

    /// End the turn: settle any open batch, cement what the turn produced, and
    /// close the dispatch bookkeeping. The live region is left empty.
    ///
    /// Shared by the three turn-enders because getting this order wrong is how
    /// a held batch outlived its turn: `flush_batch` must run before
    /// `cement_live`, or the batch cements below the answer that followed it.
    ///
    /// Returns what [`Transcript::settle_and_cement`] does: whether the
    /// reasoning window closed, so the caller can reset its clock.
    #[must_use]
    pub(super) fn end_turn(&mut self, reasoning_elapsed: std::time::Duration) -> bool {
        let closed = self.settle_and_cement(reasoning_elapsed);
        self.end_turn_dispatch();
        self.live = LiveContent::Empty;
        closed
    }

    /// Replace the live region, discarding whatever was there.
    ///
    /// Discarding is the point, and it is also the trap: overwriting `live`
    /// when an approval resolved once dropped a streamed answer outright. A
    /// caller that wants the current content kept must `cement_live()` first —
    /// this is deliberately not done here, because the turn-enders and the
    /// cancel path differ on exactly that question.
    pub(super) fn replace_live(&mut self, content: LiveContent) {
        if let LiveContent::Spinner { detail, .. } = &content {
            self.spinner_detail = detail.clone();
        }
        self.live = content;
    }

    pub(super) fn cement(&mut self, content: LiveContent) {
        self.cement_railed(content, None);
    }

    /// Append a nonterminal progress notice beside `live`, never settling the
    /// whole live region. When live Markdown has a safe paragraph boundary,
    /// that completed prefix is cemented first so the notice follows it; an
    /// open fence, table, or unbroken paragraph stays whole in `live` and only
    /// the notice itself enters scrollback. `cement` only appends to the
    /// cemented stream, so `live`, open rails, and reasoning clocks are
    /// untouched in every branch.
    pub(crate) fn cement_progress_notice(&mut self, message: String) {
        if let LiveContent::Markdown(markdown) = &self.live
            && paragraph_boundary(markdown).is_some()
        {
            self.cement_live_prefix();
        }
        self.cement(LiveContent::Notice(message));
    }

    pub(super) fn cement_activity_segment(&mut self) {
        let activity = match std::mem::replace(&mut self.live, LiveContent::Empty) {
            LiveContent::Activity(activity) => activity,
            other => {
                self.live = other;
                return;
            }
        };
        if activity.has_content() {
            self.cement(LiveContent::ActivityReceipt(activity));
        }
    }

    pub fn cement_live(&mut self) {
        let content = std::mem::replace(&mut self.live, LiveContent::Empty);
        match content {
            LiveContent::Activity(activity) if activity.has_content() => {
                self.cement(LiveContent::ActivityReceipt(activity));
            }
            content
                if !matches!(
                    content,
                    LiveContent::Empty
                        | LiveContent::Spinner { .. }
                        | LiveContent::WaitingChildren
                        | LiveContent::ToolCallPreparation(_)
                        // A compact activity that contains only a volatile
                        // preparation receipt has no durable transcript
                        // content. The preceding arm cements real activity;
                        // this arm must drop the empty remainder rather than
                        // turn it into a fictional receipt on cancellation.
                        | LiveContent::Activity(_)
                ) =>
            {
                self.cement(content);
            }
            _ => {}
        }
    }

    /// Cement only as much of the live region as stands alone, keeping the rest
    /// live. This is the overflow transition, and the only cement that happens
    /// while content is still arriving — every other caller cements at a
    /// natural end, where the whole block is already complete.
    ///
    /// Markdown is the case that matters. Cement is appended to terminal
    /// scrollback and never revised, so cementing a prefix that ends mid-table,
    /// mid-fence, or mid-word leaves two halves the renderer treats as
    /// separate documents: the table grows a second header, a numbered list
    /// restarts, an unclosed fence swallows what follows. Splitting only at a
    /// paragraph boundary keeps each cemented piece a valid document.
    ///
    /// When nothing can be split off safely this cements nothing and the
    /// viewport clips the live region instead — a briefly oversized tail is
    /// recoverable on the next frame, corrupted scrollback is not.
    pub(crate) fn cement_live_prefix(&mut self) {
        let split = match &self.live {
            LiveContent::Markdown(markdown) => paragraph_boundary(markdown),
            // An in-flight rail is the activity equivalent of a mid-fence
            // split: cementing it freezes `•` rows into scrollback that no
            // later result can revise, and on a short viewport this fires
            // repeatedly within one turn, and each firing would render the
            // same call again. Clipping an oversized tail is recoverable on the
            // next frame; corrupted scrollback is not.
            LiveContent::Activity(_) if self.has_unresolved_rail() => return,
            _ => {
                self.cement_live();
                return;
            }
        };
        let Some(at) = split else {
            return;
        };
        let LiveContent::Markdown(markdown) = &mut self.live else {
            unreachable!("only the markdown arm reaches here");
        };
        let rest = markdown.split_off(at);
        let settled = std::mem::replace(markdown, rest);
        self.cement(LiveContent::Markdown(settled));
    }

    pub(super) fn cement_railed(&mut self, content: LiveContent, rail: Option<Rail>) {
        // Resolved from the content rather than passed in, so a caller that
        // cements a subagent row cannot forget to join it: the parser that
        // reads an id for display is the one that reports which ids it read.
        let children = self
            .children
            .subset(content.named_children().iter().map(String::as_str));
        self.cement_railed_with_children(content, rail, children);
    }

    /// [`Self::cement`] with facts taken from an existing block instead of the
    /// accumulator — for an expansion companion, which must name its children
    /// exactly as the row it expands did.
    pub(super) fn cement_with_children(&mut self, content: LiveContent, children: ChildIndex) {
        self.cement_railed_with_children(content, None, children);
    }

    fn cement_railed_with_children(
        &mut self,
        content: LiveContent,
        rail: Option<Rail>,
        children: ChildIndex,
    ) {
        let mut item = CementedItem::new(self.next_cement_id, content);
        item.rail = rail;
        item.children = children;
        self.cemented.push(item);
        self.next_cement_id = self.next_cement_id.saturating_add(1);
    }

    /// The children this session knows about, for the live region's rows.
    pub(crate) fn children(&self) -> &ChildIndex {
        &self.children
    }

    /// Record what is known about a child, for the rows that name it by id.
    ///
    /// Called by `Screen` before the row that needs it cements. A later call
    /// for the same child can only add its final spend — ordinal and agent are
    /// assigned once — and reaches blocks cemented afterwards, never the ones
    /// already written.
    pub(crate) fn note_child(&mut self, id: impl Into<String>, facts: ChildFacts) {
        self.children.note(id, facts);
    }

    /// Re-freeze every cemented block's child facts from the accumulator.
    ///
    /// Bootstrap only, and ordering is the whole reason it exists: a resumed
    /// transcript is rebuilt before `restore_subagents` loads the child
    /// records, so those blocks cemented with nothing to join. This runs once
    /// the records are in, before the first frame — which is also why it may
    /// rewrite cement at all.
    pub(crate) fn rejoin_cemented_children(&mut self) {
        let Self {
            children, cemented, ..
        } = self;
        for item in cemented.iter_mut() {
            item.children =
                children.subset(item.content.named_children().iter().map(String::as_str));
        }
    }

    /// `/clear`: drop the visible transcript, keeping only the durable session
    /// header. The session stays anchored — resumed history and later
    /// `cement_session_update` notes still stack under the same root header —
    /// and `model` (a `Screen` field, not a cemented block) survives untouched.
    ///
    /// The live region is deliberately preserved: an in-flight turn keeps
    /// streaming, and its output cements onto the freshly cleared transcript
    /// when it settles. The idle "session preserves itself" invariant only
    /// concerns durable scrollback, not the active region.
    ///
    /// `next_cement_id` is NOT reset. Cement ids index `expanded_items`
    /// (expansion companions) and feed the renderer's emit-once watermark,
    /// which compares ids monotonically; recycling a cleared id could re-append
    /// stale rows. Ids keep increasing instead, which is also why the stale
    /// `expanded_items` entries are dropped here — their items are gone for
    /// good.
    pub(crate) fn clear_transcript(&mut self) {
        self.cemented
            .retain(|item| matches!(item.content, LiveContent::SessionHeader { .. }));
        self.expanded_items.clear();
    }

    /// Drop live state that a just-restored durable history already shows.
    ///
    /// The engine saves a tool result before emitting it, and an assistant
    /// message before dispatching its calls. Every settled call is therefore
    /// durable, and only unsaved streamed text and running calls stay live.
    pub(crate) fn drop_restored_live(&mut self, restored: &RestoredHistory) {
        let RestoredHistory::Open {
            results,
            assistant_saved,
            saved_requests,
        } = restored
        else {
            self.live = LiveContent::Empty;
            self.running.clear();
            self.railed.clear();
            self.batch = None;
            self.settled.clear();
            return;
        };
        match &mut self.live {
            LiveContent::Markdown(_) | LiveContent::Reasoning(_) => {
                if *assistant_saved {
                    self.live = LiveContent::Empty;
                }
            }
            LiveContent::Activity(activity) => {
                // A compact rail appends each request's reasoning, so only the
                // saved prefix from requests whose calls it holds belongs to
                // the restored receipt; equal text from an earlier segment
                // does not. The rail keeps its caption, as a reopened rail
                // does. A prefix that does not match, such as one trimmed by
                // the live-text cap, stays: a repeated thought is recoverable,
                // an erased one is not.
                let heading = activity.heading.clone();
                let thought = activity.take_reasoning();
                let unsaved = if *assistant_saved {
                    ""
                } else {
                    saved_requests
                        .iter()
                        .filter(|request| {
                            !request.answered
                                && request
                                    .calls
                                    .iter()
                                    .any(|id| activity.calls.iter().any(|call| call.id == *id))
                        })
                        .fold(thought.as_str(), |rest, request| {
                            rest.strip_prefix(request.reasoning.as_str())
                                .unwrap_or(rest)
                        })
                };
                activity.heading = heading;
                activity.push_reasoning(unsaved);
                activity.calls.retain(|call| !results.contains(&call.id));
                if !activity.has_content() && activity.preparing.is_none() {
                    self.live = LiveContent::Empty;
                }
            }
            LiveContent::Empty
            | LiveContent::Spinner { .. }
            | LiveContent::WaitingChildren
            | LiveContent::ToolCallPreparation(_)
            | LiveContent::ThoughtReceipt { .. }
            | LiveContent::ActivityReceipt(_)
            | LiveContent::ActivityExpanded(_)
            | LiveContent::ToolComplete { .. }
            | LiveContent::ToolExpanded { .. }
            | LiveContent::ReasoningExpanded(_)
            | LiveContent::ToolGroup { .. }
            | LiveContent::ToolGroupExpanded { .. }
            | LiveContent::ChildAttachment { .. }
            | LiveContent::ChildOutcome { .. }
            | LiveContent::Error(_)
            | LiveContent::ApprovalRejected { .. }
            | LiveContent::BudgetExhausted { .. }
            | LiveContent::Notice(_)
            | LiveContent::Echo(_)
            | LiveContent::SessionHeader { .. }
            | LiveContent::SessionUpdate(_) => {}
        }
        self.settled.clear();
        if let Some(roster) = &mut self.batch {
            roster.retain(|id| !results.contains(id));
            if roster.is_empty() {
                self.batch = None;
            }
        }
    }

    /// Cement the live rail once the batch it is showing has fully settled and
    /// it holds a call worth rendering in full.
    ///
    /// A mutation is only a one-line row while its segment is live; the diff
    /// arrives with the receipt (`is_promoted_call`). Waiting for the *segment*
    /// meant waiting for the whole turn, so a long turn showed `✓ edited x.rs`
    /// for minutes with no way to see what changed. The batch boundary shows it
    /// as soon as it can be shown correctly.
    ///
    /// Both conditions matter. Cementing before every dispatched call has
    /// resolved would freeze `•` rows into scrollback and re-arm the
    /// duplication `railed` guards against; cementing a read-only batch would
    /// split the chronology into segments that gained the reader nothing.
    pub(super) fn close_activity_segment_if_settled(&mut self) {
        if !self.running.is_empty() {
            return;
        }
        let LiveContent::Activity(activity) = &self.live else {
            return;
        };
        // Mutations only, not every promoted call. A failure is promoted too,
        // but it stays in the live rail on purpose — it breaks the fold run
        // there and is the thing the user is scanning for. Cementing on a
        // failure would fragment the chronology without showing anything the
        // rail row does not already say.
        let has_mutation = activity
            .calls
            .iter()
            .any(|call| is_promoted_call(call) && crate::ui::toolview::is_mutation(&call.name));
        if !has_mutation {
            return;
        }
        // The reopened rail keeps the heading so the reader sees one continuing
        // task rather than an unexplained second box. Its reasoning starts
        // empty: the text belongs to the receipt now, and carrying a copy would
        // repeat it in the next expansion.
        let heading = activity.heading.clone();
        self.batch = None;
        self.cement_activity_segment();
        self.live = LiveContent::Activity(ActivityState::resumed(heading));
    }

    /// Settle every call still running as cancelled, through the same path a
    /// real cancelled result takes.
    pub(crate) fn interrupt_running(&mut self, output: &str) {
        let running = self
            .running
            .iter()
            .map(|tool| (tool.id.clone(), tool.name.clone()))
            .collect::<Vec<_>>();
        for (id, name) in running {
            self.on_tool_result(&id, name, output.to_string(), ToolStatus::Cancelled, false);
        }
    }

    /// Drop the dispatch bookkeeping a finished turn owns. `railed` is scoped to
    /// the turn for the same reason `running` is: the next turn's calls carry
    /// fresh ids, and retaining the old set would only grow without bound.
    pub(super) fn end_turn_dispatch(&mut self) {
        self.running.clear();
        self.railed.clear();
    }

    /// Expand the most recent clipped block that does NOT already have an
    /// expansion companion — a truncated `ToolComplete` (output exceeding
    /// `MAX_TOOL_BODY_LINES`), a `ToolGroup` (whose members' bodies are hidden
    /// entirely), a reasoning block the 3-row window can clip, or a
    /// `ThoughtReceipt`, which shows a duration and none of its text — by
    /// cementing a NEW `ToolExpanded` / `ToolGroupExpanded` / `ReasoningExpanded`
    /// item holding the full content. Tools and thinking share one key and one
    /// ordering: `ctrl+o` means "show me all of the last thing I could only
    /// partly see", and repeated presses walk backwards through the transcript.
    ///
    /// Returns `false` (no-op, no cement, no status flash) when nothing clipped
    /// is left unexpanded — the caller stays silent.
    pub fn expand_latest(&mut self) -> bool {
        let item = self.cemented.iter().rev().find(|item| {
            !self.expanded_items.contains(&item.id)
                && (item.is_expandable_tool() || item.content.is_expandable_reasoning())
        });
        let Some(item) = item else {
            return false;
        };
        let id = item.id;
        // The original's frozen facts, not whatever the index holds now: an
        // expansion that named a child differently from the row it expands
        // would read as a different call.
        let children = item.children.clone();
        let Some(expansion) = expansion_of(&item.content) else {
            return false;
        };
        self.cement_with_children(expansion, children);
        self.expanded_items.insert(id);
        true
    }

    /// Expand the n-th (1-based) expandable block in chronological order, for
    /// `/expand <n>`. Unconditional selection: `/expand 1` twice appends a
    /// second companion (explicit is explicit). The target id is still recorded
    /// so a later `ctrl+o` won't re-pick it. Returns `false` (silent no-op) for
    /// `n == 0` or an out-of-range ordinal.
    ///
    /// A group is selected whole; there is no syntax for a single member.
    pub fn expand_tool(&mut self, n: usize) -> bool {
        if n == 0 {
            return false;
        }
        let expandable = self.expandable_items();
        let Some(item) = expandable.get(n - 1) else {
            return false;
        };
        let id = item.id;
        let children = item.children.clone();
        let Some(expansion) = expansion_of(&item.content) else {
            return false;
        };
        self.cement_with_children(expansion, children);
        self.expanded_items.insert(id);
        true
    }

    /// Expandable cemented items in chronological order: tools whose body
    /// exceeds the budget for their kind of result (see
    /// `toolview::is_truncated`) and groups, which hide every member's body.
    /// The renderer prefixes each with a `#n` ordinal computed from this
    /// ordering, keeping `/expand <n>` discoverable.
    pub(super) fn expandable_items(&self) -> Vec<&CementedItem> {
        self.cemented
            .iter()
            .filter(|item| item.is_expandable_tool())
            .collect()
    }

    /// Cement a held batch in dispatch order, grouping successful compatible
    /// calls and adding a rail only when multiple blocks remain.
    pub(super) fn flush_batch(&mut self) {
        if self.activity_detail == ActivityDetail::Compact {
            self.batch = None;
            self.settled.clear();
            return;
        }
        self.batch = None;
        if self.settled.is_empty() {
            return;
        }
        let mut settled = std::mem::take(&mut self.settled);
        settled.retain(|tool| !content::is_hidden_task_update(&tool.name, Some(tool.status)));
        if settled.is_empty() {
            self.settle_live();
            return;
        }
        settled.sort_by_key(|tool| tool.seq);
        self.cement_live();

        let mut counts: HashMap<&str, usize> = HashMap::new();
        for tool in &settled {
            if tool.groupable && tool.status == ToolStatus::Ok {
                *counts.entry(tool.name.as_str()).or_default() += 1;
            }
        }
        let collapsed: HashSet<&str> = counts
            .iter()
            .filter(|&(_, &count)| count >= GROUP_MIN)
            .map(|(&name, _)| name)
            .collect();

        let mut blocks = Vec::new();
        let mut emitted: HashSet<&str> = HashSet::new();
        for tool in &settled {
            let joins_group = tool.groupable
                && tool.status == ToolStatus::Ok
                && collapsed.contains(tool.name.as_str());
            if !joins_group {
                blocks.push(LiveContent::ToolComplete {
                    name: tool.name.clone(),
                    args: tool.args.clone(),
                    output: tool.output.clone(),
                    status: tool.status,
                });
            } else if emitted.insert(tool.name.as_str()) {
                blocks.push(LiveContent::ToolGroup {
                    name: tool.name.clone(),
                    members: settled
                        .iter()
                        .filter(|member| {
                            member.name == tool.name
                                && member.groupable
                                && member.status == ToolStatus::Ok
                        })
                        .map(|member| ToolGroupMember {
                            args: member.args.clone(),
                            output: member.output.clone(),
                        })
                        .collect(),
                });
            }
        }
        let last = blocks.len().saturating_sub(1);
        let railed = blocks.len() > 1;
        for (index, block) in blocks.into_iter().enumerate() {
            let rail = railed.then_some(match index {
                0 => Rail::Opening {
                    calls: settled.len(),
                },
                index if index == last => Rail::Closing,
                _ => Rail::Inside,
            });
            self.cement_railed(block, rail);
        }
        self.settle_live();
    }

    /// Whether a batch is holding resolved calls that have not cemented yet.
    pub(crate) fn has_held_results(&self) -> bool {
        !self.settled.is_empty()
    }

    /// Whether the live region is a rail holding a call that has been
    /// dispatched and not yet resolved. Such a rail cannot be cemented: its
    /// unresolved rows would be frozen into scrollback where no later result
    /// can reach them.
    pub(crate) fn has_unresolved_rail(&self) -> bool {
        let LiveContent::Activity(activity) = &self.live else {
            return false;
        };
        activity
            .calls
            .iter()
            .any(|call| call.status.is_none() && self.running.iter().any(|tool| tool.id == call.id))
    }

    pub fn set_activity_detail(&mut self, detail: ActivityDetail) -> bool {
        if self.activity_detail == detail {
            return false;
        }
        match detail {
            ActivityDetail::Compact => {
                // Verbose held results live only in `settled`, which Compact
                // rendering never reads and compact `flush_batch` clears. Move
                // them beside the still-running calls into one live compact
                // rail; `running` stays populated so compact `on_tool_result`
                // pairs each remaining result with its row by id.
                self.cement_live();
                let mut rows: Vec<(u64, ActivityCall)> = self
                    .running
                    .iter()
                    .map(|tool| {
                        (
                            tool.seq,
                            ActivityCall {
                                id: tool.id.clone(),
                                name: tool.name.clone(),
                                args: tool.args.clone(),
                                output: String::new(),
                                status: None,
                                workspace_root: self.workspace_root.clone(),
                            },
                        )
                    })
                    .chain(self.settled.iter().map(|tool| {
                        (
                            tool.seq,
                            ActivityCall {
                                id: tool.id.clone(),
                                name: tool.name.clone(),
                                args: tool.args.clone(),
                                output: tool.output.clone(),
                                status: Some(tool.status),
                                workspace_root: self.workspace_root.clone(),
                            },
                        )
                    }))
                    .collect();
                rows.sort_by_key(|(seq, _)| *seq);
                self.settled.clear();
                self.batch = None;
                if rows.is_empty() {
                    self.live = LiveContent::Empty;
                } else {
                    let mut activity = ActivityState::new();
                    activity.calls = rows.into_iter().map(|(_, row)| row).collect();
                    for call in &activity.calls {
                        self.railed.insert(call.id.clone());
                    }
                    self.live = LiveContent::Activity(activity);
                }
                self.activity_detail = detail;
            }
            ActivityDetail::Verbose => {
                // Cementing an unresolved compact rail freezes `•` rows that
                // also render live from `running`, then re-render on result.
                // Only resolved rows may cement; unresolved ones stay in
                // `running`. Clearing `batch` lets late results take the
                // immediate cement path instead of waiting on a partial roster.
                self.batch = None;
                if matches!(self.live, LiveContent::Activity(_)) {
                    if let LiveContent::Activity(activity) = &mut self.live {
                        activity.preparing = None;
                        activity.calls.retain(|call| call.status.is_some());
                    }
                    self.cement_activity_segment();
                }
                self.activity_detail = detail;
                if matches!(self.live, LiveContent::Empty)
                    && self.running.is_empty()
                    && self.settled.is_empty()
                {
                    self.settle_live();
                }
            }
        }
        true
    }

    pub(super) fn settle_live(&mut self) {
        if self.activity_detail == ActivityDetail::Compact {
            return;
        }
        self.live = if self.running.is_empty() && self.settled.is_empty() {
            LiveContent::Spinner {
                label: "Thinking".to_string(),
                detail: self.spinner_detail.clone(),
            }
        } else {
            LiveContent::Empty
        };
    }

    /// Every rail row this screen holds, cemented and live, as
    /// `(call id, resolved)`.
    ///
    /// Duplication is a property of the whole screen rather than of one region
    /// — the failure mode is a row frozen in a cemented receipt reappearing in
    /// a later live rail — so both are walked here and the sweep and the seeds
    /// share one definition of what a rail row is.
    #[cfg(test)]
    pub(crate) fn rail_rows(&self) -> Vec<(String, bool)> {
        self.cemented
            .iter()
            .filter_map(|item| match &item.content {
                LiveContent::ActivityReceipt(activity) => Some(activity),
                _ => None,
            })
            .chain(match &self.live {
                LiveContent::Activity(activity) => Some(activity),
                _ => None,
            })
            .flat_map(|activity| activity.calls.iter())
            .map(|call| (call.id.clone(), call.status.is_some()))
            .collect()
    }

    /// Append a cemented item without going through a turn.
    ///
    /// Test-only: production cement has exactly one producer, `cement_live`,
    /// which assigns the id and maintains `next_cement_id`. Tests that want a
    /// transcript with history in it should not have to drive a whole turn to
    /// get one.
    #[cfg(test)]
    pub(crate) fn push_cemented_for_test(&mut self, item: CementedItem) {
        self.cemented.push(item);
    }

    /// Drop the newest cemented item. Test-only, and the counterpart of
    /// `push_cemented_for_test`: goldens that vary one transcript row build the
    /// canonical screen and swap its tail rather than reconstructing it.
    #[cfg(test)]
    pub(crate) fn pop_cemented_for_test(&mut self) -> Option<CementedItem> {
        self.cemented.pop()
    }

    /// Put the live region into a given state directly.
    ///
    /// Test-only: production reaches every live state through a transition
    /// (`on_text_chunk`, `settle_live`, a turn-ender), each of which also
    /// maintains the batch and rail bookkeeping around it.
    #[cfg(test)]
    pub(crate) fn set_live_for_test(&mut self, live: LiveContent) {
        self.live = live;
    }

    pub(super) fn push_text(&mut self, chunk: String) {
        if self.activity_detail() == ActivityDetail::Compact && !chunk.trim().is_empty() {
            match &mut self.live {
                LiveContent::Markdown(text) => text.push_str(&chunk),
                _ => {
                    self.cement_live();
                    self.replace_live(LiveContent::Markdown(chunk));
                }
            }
            return;
        }
        match &mut self.live {
            LiveContent::Markdown(text) => text.push_str(&chunk),
            _ if chunk.trim().is_empty() => {}
            _ => {
                self.cement_live();
                self.replace_live(LiveContent::Markdown(chunk));
            }
        }
    }

    /// Close a compact reasoning window into one thought receipt.
    ///
    /// Tool calls and reasoning share the compact live value, but they do not
    /// share a lifecycle: a tool starts or answer text arrives after the
    /// reasoning window. Preserve completed calls as their own receipt, and
    /// move the thought into the receipt named after it.
    ///
    /// The thought travels with the receipt rather than with the calls beside
    /// it because the calls are optional and the thought is not: the window
    /// closes on the turn's *first* tool start and on the first answer chunk,
    /// both of which happen while `calls` is still empty. Hiding the text in
    /// an `ActivityReceipt` that those two paths never cement is how a thought
    /// that preceded its first call was dropped outright.
    pub(super) fn collapse_compact_reasoning_to_receipt(
        &mut self,
        elapsed: std::time::Duration,
    ) -> bool {
        if self.activity_detail() != ActivityDetail::Compact {
            return false;
        }
        let live = std::mem::replace(&mut self.live, LiveContent::Empty);
        match live {
            LiveContent::Activity(mut activity) if activity.has_reasoning() => {
                activity.preparing = None;
                if activity.calls.iter().any(|call| call.status.is_none()) {
                    self.live = LiveContent::Activity(activity);
                    return false;
                }
                let thought = activity.take_reasoning();
                if activity.calls.iter().any(ActivityCall::is_rail_visible) {
                    self.cement(LiveContent::ActivityReceipt(activity));
                }
                self.cement(LiveContent::ThoughtReceipt { elapsed, thought });
                true
            }
            other => {
                self.live = other;
                false
            }
        }
    }

    /// Append reasoning and report whether this call opened a new reasoning
    /// window. `Screen` owns the window's clock; the transcript only knows the
    /// content transition.
    pub(super) fn push_reasoning(&mut self, chunk: String) -> bool {
        if self.activity_detail() == ActivityDetail::Compact {
            match &mut self.live {
                LiveContent::Activity(activity) => activity.push_reasoning(&chunk),
                _ => {
                    self.cement_live();
                    let mut activity = ActivityState::new();
                    activity.push_reasoning(&chunk);
                    self.replace_live(LiveContent::Activity(activity));
                }
            }
            return false;
        }
        match &mut self.live {
            LiveContent::Reasoning(reasoning) => reasoning.push_str(&chunk),
            _ => {
                self.cement_live();
                self.replace_live(LiveContent::Reasoning(ReasoningState::new(chunk)));
                return true;
            }
        }
        false
    }

    pub(super) fn toggle_live_reasoning_visibility(&mut self) -> bool {
        let LiveContent::Reasoning(reasoning) = &mut self.live else {
            return false;
        };
        reasoning.toggle_visibility();
        true
    }

    /// Open a batch whenever it dispatched more than one call. Holding results
    /// preserves dispatch ordering and lets cemented turn rails be decided once
    /// the complete roster is known.
    pub(super) fn open_batch(&mut self, calls: &[ToolBatchCall]) {
        self.batch = (calls.len() > 1).then(|| calls.iter().map(|call| call.id.clone()).collect());
    }

    pub(super) fn on_tool_started(&mut self, id: String, name: String, args: String) {
        if self.activity_detail() == ActivityDetail::Compact {
            if !matches!(self.live, LiveContent::Activity(_)) {
                self.cement_live();
                self.replace_live(LiveContent::Activity(ActivityState::new()));
            }
            if let LiveContent::Activity(activity) = &mut self.live {
                activity.preparing = None;
                activity.calls.push(ActivityCall {
                    id: id.clone(),
                    name: name.clone(),
                    args: args.clone(),
                    output: String::new(),
                    status: None,
                    workspace_root: self.workspace_root.clone(),
                });
                self.railed.insert(id.clone());
            }
        } else {
            self.cement_live();
            self.replace_live(LiveContent::Empty);
        }
        let seq = self.next_tool_seq;
        self.next_tool_seq += 1;
        self.running.push(RunningTool {
            id,
            name,
            args,
            seq,
        });
    }

    /// Show that a file-mutation call is still being assembled by the
    /// provider, without treating it as a dispatched tool. A partial call has
    /// no id, arguments, approval, or execution right yet.
    ///
    /// Drafts arrive on a heartbeat, so most calls here update an open
    /// preparation rather than opening one. `PreparingCall::absorb` is what
    /// keeps the elapsed clock anchored to the first draft: rebuilding the
    /// payload each heartbeat would pin the meter at zero.
    pub(super) fn on_tool_call_preparing(
        &mut self,
        class: ToolCallPreparation,
        tool: String,
        args_bytes: usize,
        tick: usize,
    ) {
        if self.activity_detail() == ActivityDetail::Compact {
            match &mut self.live {
                LiveContent::Activity(activity) => {
                    let absorbed = activity
                        .preparing
                        .as_mut()
                        .is_some_and(|open| open.absorb(&tool, args_bytes));
                    if !absorbed {
                        activity.preparing =
                            Some(PreparingCall::new(class, tool, args_bytes, tick));
                    }
                    return;
                }
                _ => {
                    self.cement_live();
                    let mut activity = ActivityState::new();
                    activity.preparing = Some(PreparingCall::new(class, tool, args_bytes, tick));
                    self.replace_live(LiveContent::Activity(activity));
                }
            }
            return;
        }

        if let LiveContent::ToolCallPreparation(open) = &mut self.live
            && open.absorb(&tool, args_bytes)
        {
            return;
        }

        // A verbose reasoning window must remain durable, but the preparation
        // itself must vanish once the real call starts or the turn ends.
        self.cement_and_replace_live(LiveContent::ToolCallPreparation(PreparingCall::new(
            class, tool, args_bytes, tick,
        )));
    }

    /// Drop the pre-execution receipt when another state owns the next action.
    /// In particular, an approval modal must not leave "Preparing" behind:
    /// the model has finished its arguments and the wait is now for a person.
    pub(super) fn clear_tool_call_preparation(&mut self) {
        if let LiveContent::Activity(activity) = &mut self.live {
            activity.preparing = None;
            return;
        }
        if matches!(self.live, LiveContent::ToolCallPreparation(_)) {
            self.replace_live(LiveContent::Empty);
        }
    }

    /// Resolve a dispatch by its engine id, retaining its original name and
    /// arguments even when concurrently dispatched calls settle out of order.
    pub(super) fn on_tool_result(
        &mut self,
        id: &str,
        name: String,
        output: String,
        status: ToolStatus,
        cancelling: bool,
    ) {
        let dispatched = self
            .running
            .iter()
            .position(|tool| tool.id == id)
            .map(|index| self.running.remove(index));
        if self.activity_detail() == ActivityDetail::Compact {
            let (resolved_name, args) = dispatched
                .as_ref()
                .map(|tool| (tool.name.clone(), tool.args.clone()))
                .unwrap_or((name.clone(), String::new()));
            // Resolved as an index rather than a `&mut` row: the miss arms need
            // to reassign `self.live`, which a borrow held across the match
            // would forbid.
            let live_row = match &self.live {
                LiveContent::Activity(activity) => {
                    activity.calls.iter().position(|call| call.id == id)
                }
                _ => None,
            };
            match live_row {
                Some(index) => {
                    if let LiveContent::Activity(activity) = &mut self.live {
                        let call = &mut activity.calls[index];
                        call.output = output.clone();
                        call.status = Some(status);
                    }
                }
                // The row exists, but in a receipt that is already in terminal
                // scrollback and cannot be revised. Re-creating it in a fresh
                // rail would render the same call a second time, so the update
                // is dropped instead — loudly, because the user
                // is left looking at an unresolved `•` row.
                None if self.railed.contains(id) => {
                    tracing::warn!(
                        tool_id = id,
                        tool = %resolved_name,
                        "tool result arrived after its rail row was cemented; row stays unresolved"
                    );
                }
                None => {
                    if !matches!(self.live, LiveContent::Activity(_)) {
                        self.replace_live(LiveContent::Activity(ActivityState::new()));
                    }
                    if let LiveContent::Activity(activity) = &mut self.live {
                        activity.calls.push(ActivityCall {
                            id: id.to_string(),
                            name: resolved_name.clone(),
                            args: args.clone(),
                            output: output.clone(),
                            status: Some(status),
                            workspace_root: self.workspace_root.clone(),
                        });
                        self.railed.insert(id.to_string());
                    }
                }
            }
            // Mutations and failures are never cemented on *arrival*: doing so
            // put them above the live rail that was still counting them, so the
            // same call rendered twice and out of order. The batch boundary is
            // the earliest point at which that cannot happen, because no call
            // dispatched alongside them is still in flight.
            self.close_activity_segment_if_settled();
            // `cancelling` is deliberately unused here. The verbose paths swap
            // the live content for a "Cancelling" spinner; compact keeps the
            // chronology alive until cancellation is confirmed, and the final
            // receipt carries the cancellation marker.
            return;
        }
        if self
            .batch
            .as_ref()
            .is_some_and(|roster| roster.contains(id))
        {
            let (seq, name, args, groupable) = match dispatched {
                Some(tool) => (tool.seq, tool.name, tool.args, true),
                None => (u64::MAX, name, String::new(), false),
            };
            self.settled.push(SettledTool {
                id: id.to_string(),
                seq,
                name,
                args,
                output,
                status,
                groupable,
            });
            if self
                .batch
                .as_ref()
                .is_some_and(|roster| roster.len() == self.settled.len())
            {
                self.flush_batch();
            }
            if cancelling {
                self.replace_live(LiveContent::Spinner {
                    label: "Cancelling".to_string(),
                    detail: None,
                });
            }
            return;
        }
        let (name, args) = match dispatched {
            Some(tool) => (tool.name, tool.args),
            None => (name, String::new()),
        };
        if content::is_hidden_task_update(&name, Some(status)) {
            self.settle_live();
            return;
        }
        self.cement_live();
        self.cement(LiveContent::ToolComplete {
            name,
            args,
            output,
            status,
        });
        self.settle_live();
        if cancelling {
            self.replace_live(LiveContent::Spinner {
                label: "Cancelling".to_string(),
                detail: None,
            });
        }
    }

    /// The live verbose tool rail's rows, in dispatch order: one visible row
    /// per call so a held batch result flips its own row's marker as it lands.
    /// Grouping stays a cement-time decision in `flush_batch`, once the roster
    /// is whole; hidden `update_plan` rows are excluded just as they are there.
    pub(crate) fn live_tool_rows(&self) -> Vec<LiveToolRow> {
        let mut calls: Vec<(u64, LiveToolRow)> = self
            .running
            .iter()
            .filter(|tool| !content::is_hidden_task_update(&tool.name, None))
            .map(|tool| {
                (
                    tool.seq,
                    LiveToolRow {
                        name: tool.name.clone(),
                        args: tool.args.clone(),
                        status: None,
                    },
                )
            })
            .chain(
                self.settled
                    .iter()
                    .filter(|tool| !content::is_hidden_task_update(&tool.name, Some(tool.status)))
                    .map(|tool| {
                        (
                            tool.seq,
                            LiveToolRow {
                                name: tool.name.clone(),
                                args: tool.args.clone(),
                                status: Some(tool.status),
                            },
                        )
                    }),
            )
            .collect();
        calls.sort_by_key(|(seq, _)| *seq);
        calls.into_iter().map(|(_, row)| row).collect()
    }

    /// Number of dispatched calls the live tool presentation still owns.
    ///
    /// Counts every in-flight and held call, including hidden `update_plan`
    /// calls that `live_tool_rows` omits, so work is never reported as settled
    /// while a dispatch is still outstanding.
    pub(crate) fn live_tool_count(&self) -> usize {
        self.running.len() + self.settled.len()
    }
}
