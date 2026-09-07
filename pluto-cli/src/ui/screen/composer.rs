//! `Composer` — the input buffer, its readline-style recall history, the
//! steers typed mid-turn, and the prompt block that gates submission.

use pluto_engine::agent::{
    MAX_PENDING_STEER_BYTES, MAX_PENDING_STEERS, SteerId, SteerRejection, SteerRequest,
};

use super::PromptBlock;

pub(crate) const MAX_PROMPT_HISTORY: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingSteer {
    pub(crate) id: SteerId,
    pub(crate) text: String,
}

/// Session-scoped recall of submitted prompts, readline-style: Up walks
/// toward older entries, Down walks back toward the live draft.
///
/// Owned by the composer rather than in a component because it is
/// single-model state with a lifecycle tied to the two submission funnels
/// (`submit_input` / `submit_steer`). Never persisted; a fresh run starts
/// with empty recall.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PromptHistory {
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
pub(crate) struct Composer {
    input: String,
    steers: Vec<PendingSteer>,
    steer_notice: Option<String>,
    restored_steer_prefix_bytes: usize,
    block: Option<PromptBlock>,
    history: PromptHistory,
}

impl Composer {
    pub(crate) fn new() -> Self {
        Self {
            input: String::new(),
            steers: Vec::new(),
            steer_notice: None,
            restored_steer_prefix_bytes: 0,
            block: None,
            history: PromptHistory::default(),
        }
    }

    // --- input buffer ---

    pub(crate) fn text(&self) -> &str {
        &self.input
    }

    pub(crate) fn set_input(&mut self, text: impl Into<String>) {
        self.input = text.into();
    }

    pub(crate) fn clear(&mut self) {
        self.input.clear();
    }

    pub(crate) fn push_char(&mut self, c: char) {
        self.input.push(c);
    }

    pub(crate) fn pop_char(&mut self) {
        self.input.pop();
    }

    fn take(&mut self) -> String {
        std::mem::take(&mut self.input)
    }

    // --- recall history ---

    pub(crate) fn reset_browsing(&mut self) {
        self.history.reset_browsing();
    }

    /// Read-only views for tests; the walk itself goes through `history_up` /
    /// `history_down` so the draft and position invariants stay enforced.
    #[cfg(test)]
    pub(crate) fn history_entries(&self) -> &[String] {
        &self.history.entries
    }

    #[cfg(test)]
    pub(crate) fn history_position(&self) -> Option<usize> {
        self.history.position
    }

    /// Up at the composer: recall the previous submitted prompt, or `None`
    /// when there is nothing to recall. The first press saves the live draft;
    /// repeated presses walk toward the oldest entry, clamped so the walk
    /// never falls off the top. The caller installs the returned entry, which
    /// keeps the "palette open iff input starts with `/`" invariant even when
    /// a recalled entry is a slash command.
    pub(crate) fn history_up(&mut self) -> Option<String> {
        if self.history.entries.is_empty() {
            return None;
        }
        match self.history.position {
            None => {
                self.history.draft = self.input.clone();
                self.history.position = Some(self.history.entries.len() - 1);
            }
            Some(position) => {
                self.history.position = Some(position.saturating_sub(1));
            }
        }
        let position = self.history.position?;
        let Some(entry) = self.history.entries.get(position).cloned() else {
            self.history.reset_browsing();
            return None;
        };
        Some(entry)
    }

    /// Down from a recalled entry: walk toward the newest. Past the newest,
    /// the saved draft is restored and browsing ends; on a live composer
    /// (nothing was recalled) this is `None`, so multi-row cursor movement is
    /// unaffected.
    pub(crate) fn history_down(&mut self) -> Option<String> {
        let position = self.history.position?;
        let next = position.saturating_add(1);
        if next >= self.history.entries.len() {
            let draft = std::mem::take(&mut self.history.draft);
            self.history.position = None;
            Some(draft)
        } else {
            self.history.position = Some(next);
            Some(self.history.entries[next].clone())
        }
    }

    // --- submission ---

    /// Empty the composer for a submitted prompt: nothing to submit on an
    /// empty buffer, and only a prompt that actually left the composer is
    /// worth recalling.
    pub(crate) fn take_submitted(&mut self) -> Option<String> {
        if self.input.is_empty() {
            return None;
        }
        let input = self.take();
        self.history.record(&input);
        self.restored_steer_prefix_bytes = 0;
        self.steer_notice = None;
        Some(input)
    }

    /// Empty the composer for a steer typed mid-turn, honoring the pending
    /// count and byte limits — a refusal lands in `steer_notice`, not in the
    /// transcript, because the turn is still running. Only accepted steers
    /// are recalled: every refusal path returns before the history write.
    pub(crate) fn accept_steer(&mut self) -> Option<SteerRequest> {
        if self.input.is_empty() {
            return None;
        }
        if self.steers.len() >= MAX_PENDING_STEERS {
            self.steer_notice = Some(format!("At most {MAX_PENDING_STEERS} pending steers"));
            return None;
        }
        let pending_bytes = self
            .steers
            .iter()
            .map(|steer| steer.text.len())
            .sum::<usize>();
        if pending_bytes.saturating_add(self.input.len()) > MAX_PENDING_STEER_BYTES {
            self.steer_notice = Some("Pending steers exceed the 32 KiB limit".to_string());
            return None;
        }
        let text = self.take();
        self.history.record(&text);
        self.restored_steer_prefix_bytes = 0;
        let id = SteerId::from(uuid::Uuid::new_v4().to_string());
        self.steers.push(PendingSteer {
            id: id.clone(),
            text: text.clone(),
        });
        self.steer_notice = None;
        Some(SteerRequest::new(id, text))
    }

    // --- pending steers ---

    pub(crate) fn steers(&self) -> impl Iterator<Item = &PendingSteer> {
        self.steers.iter()
    }

    pub(crate) fn steer_notice(&self) -> Option<&str> {
        self.steer_notice.as_deref()
    }

    /// Remove the applied steer and hand its text back for the echo the
    /// caller cements.
    pub(crate) fn settle_steer(&mut self, id: &SteerId) -> Option<String> {
        let index = self.steers.iter().position(|steer| &steer.id == id)?;
        let steer = self.steers.remove(index);
        self.steer_notice = None;
        Some(steer.text)
    }

    /// A rejected steer is restored to the composer rather than dropped: the
    /// user typed it mid-turn and must be able to resubmit it. The insertion
    /// lands after whatever earlier restored steers left at the front, so
    /// rejects replay in their original order.
    pub(crate) fn reject_steer(&mut self, id: &SteerId, reason: SteerRejection) {
        let Some(index) = self.steers.iter().position(|steer| &steer.id == id) else {
            return;
        };
        let steer = self.steers.remove(index);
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

    // --- prompt block ---

    pub(crate) fn block(&self) -> Option<PromptBlock> {
        self.block
    }

    pub(crate) fn set_block(&mut self, block: Option<PromptBlock>) {
        self.block = block;
    }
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
