//! Transcript and task-panel transitions coordinated with the turn.

use crate::ui::task_list::TaskListState;
use crate::ui::transcript::{ActivityDetail, LiveContent, Transcript};
use pluto_engine::tools::PlanReport;

use super::Screen;

impl Screen {
    /// Settle the live region at a boundary that cements it, handing the
    /// transcript the reasoning clock it cannot read for itself and resetting
    /// that clock when the window closed.
    ///
    /// Every cement boundary goes through here or through [`Screen::end_turn`]
    /// beside it, so the compact reasoning window cannot be left open by one
    /// caller and closed by the next.
    pub(super) fn settle_live_region(&mut self) {
        let elapsed = self.turn.reasoning_elapsed();
        if self.transcript.settle_and_cement(elapsed) {
            self.turn.clear_reasoning_started();
        }
    }

    /// [`Screen::settle_live_region`] for the paths that also end the turn.
    /// Kept whole rather than composed from its parts: `Transcript::end_turn`
    /// exists because the order of settling and dispatch bookkeeping is a trap.
    pub(super) fn end_turn(&mut self) {
        let elapsed = self.turn.reasoning_elapsed();
        if self.transcript.end_turn(elapsed) {
            self.turn.clear_reasoning_started();
        }
    }

    pub fn set_auto_approve(&mut self, enabled: bool) {
        self.auto_approve = enabled;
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

    pub(crate) fn cement_task_list(&mut self) {
        let Some(state) = self.task_list.as_mut() else {
            return;
        };
        let output = match state.take_cement_payload() {
            Ok(Some(output)) => output,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, "could not serialize task list for transcript");
                return;
            }
        };
        self.transcript.cement(LiveContent::ToolComplete {
            name: "update_plan".to_string(),
            args: String::new(),
            output,
            status: pluto_engine::agent::ToolStatus::Ok,
        });
    }

    pub(crate) fn accept_task_list(&mut self, report: PlanReport) {
        if report.items.is_empty() {
            if let Some(state) = self.task_list.as_mut() {
                state.request_clear();
            } else {
                self.task_list = Some(TaskListState::pending_clear());
            }
            return;
        }
        self.task_list = Some(TaskListState::new(report));
    }

    pub(crate) fn settle_task_list_if_ready(&mut self) {
        if self.transcript.live_tool_count() > 0 {
            return;
        }
        if self
            .task_list
            .as_ref()
            .is_some_and(TaskListState::clear_pending)
        {
            self.cement_task_list();
            self.task_list = None;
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

    /// Toggle the current verbose reasoning preview when that block is visible.
    /// Compact activity and Zen keep their existing presentation unchanged.
    pub(crate) fn toggle_reasoning_fold(&mut self) -> bool {
        if !self.turn.is_busy()
            || !self.statusline.layout().shows_reasoning()
            || self.transcript.activity_detail() != ActivityDetail::Verbose
        {
            return false;
        }
        self.transcript.toggle_live_reasoning_visibility()
    }

    /// Record the workspace every subsequent tool call resolves against.
    /// Stamped onto each call rather than read at render time: a restored
    /// session's rows belong to the workspace they were made in, which need
    /// not be the one running now.
    /// Use ASCII lettering for the session header. Bootstrap-time, before
    /// `start_session` cements it.
    pub fn set_ascii_glyphs(&mut self, ascii: bool) {
        self.ascii_glyphs = ascii;
    }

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
}
