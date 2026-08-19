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

use std::collections::{HashMap, HashSet};

use pluto_engine::agent::ToolStatus;

use super::components::transcript::is_promoted_call;
use super::screen::{
    ActivityDetail, ActivityState, CementedItem, LiveContent, Rail, RunningTool, SettledTool,
    ToolGroupMember, expansion_of, paragraph_boundary,
};
use super::toolview::GROUP_MIN;

/// The transcript's state: cemented scrollback, the live region, and the
/// bookkeeping that governs what may cross between them.
///
/// Fields are `pub(super)` only while `Screen` still holds the methods that
/// operate on them; they become private as those methods move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcript {
    /// The in-progress region.
    pub(super) live: LiveContent,
    /// Terminal scrollback, oldest first. Append-once.
    pub(super) cemented: Vec<CementedItem>,
    /// Tool calls dispatched and not yet resolved, in dispatch order. Part of
    /// the live region — a running tool cannot be cemented, since cement is
    /// written to terminal scrollback once and never revised.
    pub(super) running: Vec<RunningTool>,
    /// Every call id that has already been written into an `ActivityState`
    /// during this turn, whether that state is still live or has since been
    /// cemented.
    ///
    /// Cement is appended to terminal scrollback and never revised, so a call
    /// whose row is already cemented cannot be updated in place — and must not
    /// be re-created in a fresh rail either, which is exactly how the same call
    /// came to render two and three times. Membership here is the structural
    /// guard: `on_tool_result` may only push a call this set has never seen.
    pub(super) railed: HashSet<String>,
    /// Ids of the open batch, or `None` when nothing is being held.
    ///
    /// Set for every batch of two or more calls (see `on_tool_batch`); a lone
    /// call keeps cementing the moment it lands. Holding is what makes grouping
    /// and the turn rail possible, and it is also what reorders cement into
    /// dispatch order.
    pub(super) batch: Option<HashSet<String>>,
    /// Resolved calls of the open batch, awaiting `flush_batch`.
    pub(super) settled: Vec<SettledTool>,
    pub(super) next_tool_seq: u64,
    /// Cement ids of clipped items — truncated tools and clipped reasoning —
    /// that already have an expansion companion (created via `ctrl+o` or
    /// `/expand`). Repeated `ctrl+o` picks the most recent clipped item NOT in
    /// this set, so it walks back through the transcript instead of duplicating
    /// the newest expansion. Explicit `/expand <n>` ignores the set for selection
    /// (explicit is explicit) but still records its target, keeping the
    /// "one companion per tool" rule consistent across both entry points.
    pub(super) expanded_items: HashSet<u64>,
    pub(super) next_cement_id: u64,
    /// How much of each tool call the transcript renders.
    pub(super) activity_detail: ActivityDetail,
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

    /// The in-progress region: what the model is currently producing.
    pub fn live(&self) -> &LiveContent {
        &self.live
    }

    /// Tool calls dispatched and not yet resolved, in dispatch order.
    pub(crate) fn running(&self) -> &[RunningTool] {
        &self.running
    }

    /// How much of each tool call is rendered.
    pub fn activity_detail(&self) -> ActivityDetail {
        self.activity_detail
    }

    pub(super) fn cement(&mut self, content: LiveContent) {
        self.cement_railed(content, None);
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
            content if !matches!(content, LiveContent::Empty | LiveContent::Spinner { .. }) => {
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
            // repeatedly within one turn — which is how the same call reached
            // three copies. Clipping an oversized tail is recoverable on the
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
        let mut item = CementedItem::new(self.next_cement_id, content);
        item.rail = rail;
        self.cemented.push(item);
        self.next_cement_id = self.next_cement_id.saturating_add(1);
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
    /// entirely), or a reasoning block the 3-row window can clip — by cementing
    /// a NEW `ToolExpanded` / `ToolGroupExpanded` / `ReasoningExpanded` item
    /// holding the full content. Tools and thinking share one key and one
    /// ordering: `ctrl+o` means "show me all of the last thing I could only
    /// partly see", and repeated presses walk backwards through the transcript.
    ///
    /// Returns `false` (no-op, no cement, no status flash) when nothing clipped
    /// is left unexpanded — the caller stays silent.
    pub fn expand_latest(&mut self) -> bool {
        let item = self.cemented.iter().rev().find(|item| {
            !self.expanded_items.contains(&item.id)
                && (item.content.is_expandable_tool() || item.content.is_clippable_reasoning())
        });
        let Some(item) = item else {
            return false;
        };
        let id = item.id;
        let Some(expansion) = expansion_of(&item.content) else {
            return false;
        };
        self.cement(expansion);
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
        let Some(expansion) = expansion_of(&item.content) else {
            return false;
        };
        self.cement(expansion);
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
            .filter(|item| item.content.is_expandable_tool())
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
        self.cement_activity_segment();
        self.activity_detail = detail;
        true
    }

    pub(super) fn settle_live(&mut self) {
        if self.activity_detail == ActivityDetail::Compact {
            return;
        }
        self.live = if self.running.is_empty() && self.settled.is_empty() {
            LiveContent::Spinner {
                label: "Thinking".to_string(),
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
}
