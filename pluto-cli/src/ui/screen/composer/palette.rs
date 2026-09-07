//! Slash-command completion owned by the composer.
//!
//! Input text and palette state are one invariant: editing a slash command
//! must update the candidates, and recalling or completing text must update the
//! palette. Keeping this implementation below `Composer` prevents a second
//! mutable owner from drifting away from the input buffer.

use crate::ui::command::{CommandParseError, CommandRegistry, CompletionItem};
use crate::ui::screen::statusline::StatusLine;

/// Cursor state for the open slash-command palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteState {
    /// Path of groups (or the command path while selecting an enum value).
    pub path: crate::ui::command::CommandPath,
    /// Index into the current filtered candidate list.
    pub selected: usize,
    /// Stable row identity retained across filtering and refreshes.
    pub selected_key: Option<CompletionItem>,
    /// Command whose enum values are currently being completed.
    pub argument_command: Option<crate::ui::command::CommandId>,
    /// True when Esc explicitly hid the palette for the current input.
    pub dismissed: bool,
    pub statusline_editor: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Palette {
    open: Option<PaletteState>,
    error: Option<CommandParseError>,
}

impl Palette {
    pub(crate) fn new() -> Self {
        Self {
            open: None,
            error: None,
        }
    }

    /// The open palette state, `None` when closed.
    pub(crate) fn state(&self) -> Option<&PaletteState> {
        self.open.as_ref()
    }

    pub(crate) fn state_mut(&mut self) -> Option<&mut PaletteState> {
        self.open.as_mut()
    }

    /// Install an open palette. Entry points build the state they need; the
    /// reconciliation in `refresh` owns everything derived from the input.
    pub(crate) fn open(&mut self, state: PaletteState) {
        self.open = Some(state);
    }

    pub(crate) fn close(&mut self) {
        self.open = None;
    }

    /// Whether the statusline editor owns the open palette.
    pub(crate) fn is_statusline_editor(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|palette| palette.statusline_editor && !palette.dismissed)
    }

    /// Whether an open palette is showing (not explicitly dismissed).
    pub(crate) fn is_visible(&self) -> bool {
        self.open.as_ref().is_some_and(|palette| !palette.dismissed)
    }

    /// The typed prefix past the command path — the text being completed.
    pub(crate) fn prefix<'a>(&self, input: &'a str) -> &'a str {
        let text = input.strip_prefix('/').unwrap_or_default();
        let path_len = self
            .open
            .as_ref()
            .map_or(0, |palette| palette.path.segment_count());
        text.split_whitespace().nth(path_len).unwrap_or("")
    }

    /// The currently matching entries at the active group path, or `[]` when
    /// the palette is dismissed or nothing matches. The typed prefix is
    /// matched against root names or submenu leaf slugs.
    pub(crate) fn candidates(
        &self,
        registry: &CommandRegistry,
        input: &str,
    ) -> Vec<CompletionItem> {
        let Some(palette) = self.open.as_ref() else {
            return Vec::new();
        };
        if palette.dismissed || !input.starts_with('/') {
            return Vec::new();
        }
        let prefix = self.prefix(input);
        palette.argument_command.as_ref().map_or_else(
            || registry.palette_completion(&palette.path, prefix),
            |command| registry.argument_values(command, prefix),
        )
    }

    /// Whether the root palette is open and matching nothing — the shape the
    /// renderer shows the "no such command" row for.
    pub(crate) fn root_no_match(&self, registry: &CommandRegistry, input: &str) -> bool {
        self.open
            .as_ref()
            .is_some_and(|palette| palette.path.is_root() && palette.argument_command.is_none())
            && self.is_visible()
            && self.candidates(registry, input).is_empty()
    }

    /// The currently selected command, if the palette is open and the
    /// selection indexes a candidate.
    pub(crate) fn selected_item(
        &self,
        registry: &CommandRegistry,
        input: &str,
    ) -> Option<CompletionItem> {
        let palette = self.open.as_ref()?;
        self.candidates(registry, input)
            .get(palette.selected)
            .cloned()
    }

    /// Move the palette selection by `delta`, wrapping at both ends. No-op when
    /// the palette is closed or nothing matches.
    pub(crate) fn step(&mut self, registry: &CommandRegistry, input: &str, delta: isize) {
        if self.is_statusline_editor() {
            self.move_selection(delta);
            return;
        }
        let Some(current) = self.open.as_ref().map(|palette| palette.selected) else {
            return;
        };
        let candidates = self.candidates(registry, input);
        if candidates.is_empty() {
            return;
        }
        let selected = (current as isize + delta).rem_euclid(candidates.len() as isize) as usize;
        let selected_key = candidates.get(selected).cloned();
        let Some(palette) = self.open.as_mut() else {
            return;
        };
        palette.selected = selected;
        palette.selected_key = selected_key;
    }

    /// Statusline-editor navigation: the selection indexes the segment list,
    /// which is fixed-length, so it wraps over `StatusLine::ALL` rather than
    /// over whatever the registry matched.
    fn move_selection(&mut self, delta: isize) {
        if let Some(palette) = self.open.as_mut() {
            palette.selected = (palette.selected as isize + delta)
                .rem_euclid(StatusLine::ALL.len() as isize) as usize;
        }
    }

    /// Mark the open palette explicitly dismissed. No-op when closed.
    pub(crate) fn dismiss(&mut self) {
        if let Some(palette) = self.open.as_mut() {
            palette.dismissed = true;
        }
    }

    /// Record a parse failure and re-show the palette it belongs to.
    pub(crate) fn set_error(&mut self, error: CommandParseError) {
        self.error = Some(error);
        if let Some(palette) = self.open.as_mut() {
            palette.dismissed = false;
        }
    }

    pub(crate) fn error(&self) -> Option<&CommandParseError> {
        self.error.as_ref()
    }

    pub(crate) fn clear_error(&mut self) {
        self.error = None;
    }
}
