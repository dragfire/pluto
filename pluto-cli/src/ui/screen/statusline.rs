//! `StatuslineState` — the status line's persisted configuration, the draft
//! its editor works on, and the transcript/zen layout the line belongs to.

use super::{StatusLineConfig, UiLayout};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatuslineState {
    config: StatusLineConfig,
    /// The editor's working copy, `Some` only while the editor is open.
    /// Reads during an edit see the draft; a cancel discards it, a commit
    /// promotes it over `config`.
    draft: Option<StatusLineConfig>,
    layout: UiLayout,
}

impl StatuslineState {
    pub(crate) fn new() -> Self {
        Self {
            config: StatusLineConfig::default(),
            draft: None,
            layout: UiLayout::Transcript,
        }
    }

    pub(crate) fn config(&self) -> StatusLineConfig {
        self.config
    }

    /// Bootstrap-time write, like `apply_config`; later changes come from the
    /// editor's commit.
    pub(crate) fn set_config(&mut self, config: StatusLineConfig) {
        self.config = config;
    }

    /// What the editor is currently working from: the draft while an edit is
    /// open, otherwise the persisted configuration. The rendered line reads
    /// this, so a half-finished edit is visible as it is built.
    pub(crate) fn effective(&self) -> StatusLineConfig {
        self.draft.unwrap_or(self.config)
    }

    /// Open the editor: snapshot the configuration into the draft.
    pub(crate) fn open_edit(&mut self) {
        self.draft = Some(self.config);
    }

    /// Toggle the segment at `index` of the working copy.
    pub(crate) fn toggle_at(&mut self, index: usize) {
        let mut draft = self.effective();
        let status = draft.at(index);
        draft.set(status, !draft.is_visible(status));
        self.draft = Some(draft);
    }

    /// Move the segment at `*index` by `delta` within the working copy. The
    /// cursor travels through `*index` because the caller owns it: the palette
    /// selection and the segment order move together or not at all.
    pub(crate) fn move_entry(&mut self, index: &mut usize, delta: isize) {
        let mut draft = self.effective();
        draft.move_entry(index, delta);
        self.draft = Some(draft);
    }

    /// Promote the draft over the configuration; a no-op when no edit is open.
    pub(crate) fn commit(&mut self) {
        if let Some(draft) = self.draft.take() {
            self.config = draft;
        }
    }

    /// Discard the draft. The configuration is unchanged.
    pub(crate) fn cancel_edit(&mut self) {
        self.draft = None;
    }

    pub(crate) fn layout(&self) -> UiLayout {
        self.layout
    }

    /// Whether the layout actually changed; the caller cements an
    /// announcement only on a real switch.
    pub(crate) fn set_layout(&mut self, layout: UiLayout) -> bool {
        if self.layout == layout {
            return false;
        }
        self.layout = layout;
        true
    }
}
