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

use std::collections::HashSet;

use super::screen::{ActivityDetail, CementedItem, LiveContent, RunningTool, SettledTool};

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
}
