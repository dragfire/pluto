//! `StatuslineState` — the status line's persisted configuration, the draft
//! its editor works on, and the transcript/zen layout the line belongs to.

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
    Subagents,
}

impl StatusLine {
    pub const ALL: [Self; 8] = [
        Self::Agent,
        Self::Layout,
        Self::Context,
        Self::Input,
        Self::Output,
        Self::Model,
        Self::Approval,
        Self::Subagents,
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
            Self::Subagents => "subagents",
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
    order: [StatusLine; 8],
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

    pub(crate) fn is_visible(&self, status: StatusLine, auto_approve: bool) -> bool {
        self.effective().is_visible(status) || (status == StatusLine::Approval && auto_approve)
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
