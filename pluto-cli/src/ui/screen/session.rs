//! Session onboarding, notices, and report-facing coordination.

use crate::ui::overlay::OverlayState;
use crate::ui::transcript::{LiveContent, SessionHeaderMeta};
use pluto_engine::models::RefreshReport;
use pluto_engine::tools::DiffOutcome;

use super::Screen;
use super::composer::PromptBlock;

impl Screen {
    /// Start the session in the unconfigured state: say so in the transcript,
    /// and open the provider form so the first run's answer is one keystroke
    /// away rather than a command the user has to know about.
    ///
    /// Called at bootstrap, after `start_session` — the notice is a session
    /// update, which only cements below a session header.
    pub fn begin_provider_onboarding(&mut self) {
        self.composer.set_block(Some(PromptBlock::NoProvider));
        self.open_provider_setup();
    }

    /// Providers work but nothing is selected: refuse prompts and open the
    /// model picker, which is the remedy in the same way the provider form is
    /// the remedy for having no provider at all.
    pub fn begin_model_selection(&mut self) {
        self.composer.set_block(Some(PromptBlock::NoModel));
        self.open_model_picker();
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
        self.model_refresh.settle(report);
        let snapshot = self.model_refresh.snapshot().clone();
        if let Some(picker) = self
            .modals
            .overlay_mut()
            .and_then(OverlayState::model_picker_mut)
        {
            picker.set_refreshing(false);
            picker.set_refresh(snapshot);
        }
        for message in crate::ui::transcript::reports::refresh_messages(report) {
            self.cement_session_update(message);
        }
    }

    /// Render `/diff`: turn the engine's per-path outcomes into cemented
    /// blocks. A changed path becomes a themed, collapsible mutation block
    /// (reusing the synthetic `diff` tool name so `toolview` renders the real
    /// colored rows); no changes becomes a muted notice; and a lone `NotTracked`
    /// becomes the corresponding muted notice rather than an empty view.
    pub fn cement_session_diff(&mut self, outcomes: Vec<DiffOutcome>) {
        for content in crate::ui::transcript::reports::diff_content(outcomes) {
            self.transcript.cement(content);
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
        match self.selection.model().is_empty() {
            true => self.begin_model_selection(),
            false => self.composer.set_block(None),
        }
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
}

use pluto_engine::history::HistoryEntry;
use pluto_engine::history::IdentifiedHistoryEntry;

impl Screen {
    pub fn restore_entries(&mut self, entries: &[HistoryEntry], limit: usize) {
        let blocks = crate::ui::transcript::replay::restore_entries(
            entries,
            limit,
            self.transcript.activity_detail(),
            self.transcript.workspace_root(),
        );
        for block in blocks {
            self.transcript.cement(block);
        }
    }

    pub(crate) fn restore_identified_entries(
        &mut self,
        entries: &[IdentifiedHistoryEntry],
        limit: usize,
    ) {
        self.subagents.note_identified_entries(entries);
        let entries = entries
            .iter()
            .map(|identified| identified.entry.clone())
            .collect::<Vec<_>>();
        self.restore_entries(&entries, limit);
    }

    /// Bootstrap the header after preferences are applied and before restored
    /// history. A session gets exactly one root header.
    pub fn start_session(&mut self, session_id: impl Into<String>) {
        if self
            .transcript()
            .cemented()
            .iter()
            .any(|item| matches!(item.content, LiveContent::SessionHeader { .. }))
        {
            return;
        }
        self.session_id = session_id.into();
        let meta = self.header_meta();
        self.transcript.cement(LiveContent::SessionHeader(meta));
    }

    /// Resolve what the header shows from state already applied by bootstrap.
    ///
    /// The session id is deliberately absent: it stays in [`Screen::session_id`]
    /// and is reachable through `/resume`, but it is not orientation a reader
    /// needs on every launch.
    fn header_meta(&self) -> SessionHeaderMeta {
        SessionHeaderMeta {
            tip: crate::ui::tips::Tip::for_session(&self.session_id),
            workspace: self
                .transcript()
                .workspace_root()
                .map(|root| crate::paths::home_relative(&root))
                .unwrap_or_default(),
            ascii: self.ascii_glyphs,
        }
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
        self.cement_session_update(format!(
            "Model changed to {}{scope}",
            self.selection.model()
        ));
    }

    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }

    pub(crate) fn cement_session_update(&mut self, message: String) {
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
}
