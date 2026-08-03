use std::collections::HashSet;

use crate::ui::command::CommandNode;
use pluto_engine::agent::{AgentEvent, ToolStatus};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveContent {
    Empty,
    Spinner {
        label: String,
    },
    Markdown(String),
    Reasoning(String),
    ToolRunning {
        name: String,
        args: String,
    },
    ToolComplete {
        name: String,
        args: String,
        output: String,
        status: ToolStatus,
    },
    /// A user-requested full re-render of a previously truncated tool's output
    /// (see `Screen::expand_latest_tool` / `Screen::expand_tool`). Always
    /// cemented as a NEW item — the truncated `ToolComplete` original is never
    /// mutated. Its body renders in both layouts (explicit override of zen's
    /// summary-only rule). No `status`: the `↳` header is neutral; the
    /// original summary line already carries ✓/✗.
    ToolExpanded {
        name: String,
        args: String,
        output: String,
    },
    Error(String),
    Echo(String),
}

/// Agent operating mode, surfaced in the status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Plan,
    Build,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Plan => "plan",
            Mode::Build => "build",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "plan" => Some(Mode::Plan),
            "build" => Some(Mode::Build),
            _ => None,
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Mode::Plan => Mode::Build,
            Mode::Build => Mode::Plan,
        }
    }
}

/// The terminal layout / presentation grammar. Two modes, per the chosen
/// design (`docs/tui-designs-stress.html`, design A):
/// - `Transcript`: full chrome — `›` echo prefix, `∴` reasoning, boxed input,
///   status line, tool output bodies.
/// - `Zen`: whitespace-lean — no input box chrome, no status line, reasoning
///   hidden, tool output bodies suppressed (summaries only).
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

    /// Zen suppresses the status line.
    pub fn shows_status(self) -> bool {
        !matches!(self, UiLayout::Zen)
    }
}

/// Default context window (tokens) used when no configured limit is supplied.
pub const DEFAULT_CONTEXT_LIMIT: u32 = 200_000;

/// Maximum number of tool output lines rendered for a `ToolComplete` item.
/// Longer bodies are truncated at render time (see `view::render_tool`); the
/// full output is reachable via `/expand` / `ctrl+o`, which cements a new
/// `ToolExpanded` item. Single source of truth: `view` imports this.
pub const MAX_TOOL_BODY_LINES: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CementedItem {
    pub(crate) id: u64,
    pub(crate) content: LiveContent,
}

/// The outcome of executing a slash command. `SetTheme` carries a bundled slug
/// and is resolved by the application layer; `SetLayout` is applied by
/// `Screen::apply_effect`. `Expand(None)` expands the most recent truncated
/// tool; `Expand(Some(n))` expands the n-th (1-based). `Quit` tells the
/// controller to leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandEffect {
    SetTheme(&'static str),
    SetLayout(UiLayout),
    Expand(Option<usize>),
    Quit,
}

/// Cursor state for the open slash-command palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteState {
    /// Path of group names from the root to the active submenu.
    pub path: Vec<&'static str>,
    /// Index into the current filtered candidate list.
    pub selected: usize,
    /// True when Esc explicitly hid the palette for the current input.
    pub dismissed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    pub live: LiveContent,
    pub(crate) cemented: Vec<CementedItem>,
    pub input: String,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub mode: Mode,
    pub layout: UiLayout,
    pub context_limit: u32,
    pub tick: usize,
    busy: bool,
    /// Open slash-command palette. The invariant "open iff input starts with
    /// `/`" is maintained centrally by `refresh_palette` (called from
    /// `push_char`/`pop_char`) plus explicit dismissal in `submit_input`.
    palette: Option<PaletteState>,
    /// Cement ids of truncated `ToolComplete` items that already have a
    /// `ToolExpanded` companion (created via `ctrl+o` or `/expand`). Repeated
    /// `ctrl+o` picks the most recent truncated tool NOT in this set, so it
    /// cycles to progressively older tools instead of duplicating the newest
    /// expansion. Explicit `/expand <n>` ignores the set for selection
    /// (explicit is explicit) but still records its target, keeping the
    /// "one companion per tool" rule consistent across both entry points.
    expanded_tools: HashSet<u64>,
    next_cement_id: u64,
}

impl Default for Screen {
    fn default() -> Self {
        Self::new()
    }
}

impl Screen {
    pub fn new() -> Self {
        Self {
            live: LiveContent::Empty,
            cemented: Vec::new(),
            input: String::new(),
            input_tokens: 0,
            output_tokens: 0,
            mode: Mode::Build,
            layout: UiLayout::Transcript,
            context_limit: DEFAULT_CONTEXT_LIMIT,
            tick: 0,
            busy: false,
            palette: None,
            expanded_tools: HashSet::new(),
            next_cement_id: 1,
        }
    }

    pub fn push_char(&mut self, c: char) {
        self.input.push(c);
        self.refresh_palette();
    }

    pub fn pop_char(&mut self) {
        self.input.pop();
        self.refresh_palette();
    }

    /// Replace the whole input buffer and reconcile the palette state. Central
    /// entry point for completing a command or injecting text (paste/controller).
    pub fn set_input(&mut self, input: impl Into<String>) {
        self.input = input.into();
        self.refresh_palette();
    }

    /// The raw input buffer.
    pub fn input_chars(&self) -> &str {
        &self.input
    }

    /// Clear the input and close any open palette (used after executing or
    /// completing a slash command). Keeps the "palette open iff input starts
    /// with `/`" invariant.
    pub fn clear_input_and_dismiss(&mut self) {
        self.input.clear();
        self.palette = None;
    }

    /// Open palette state. Returns `None` when the palette is closed.
    pub fn palette(&self) -> Option<PaletteState> {
        self.palette.clone()
    }

    /// The currently matching entries at the active group path, or `[]` when
    /// the palette is dismissed or nothing matches. The typed prefix is
    /// matched against root names or submenu leaf slugs.
    pub fn palette_candidates(&self) -> Vec<&'static CommandNode> {
        let Some(palette) = self.palette.as_ref() else {
            return Vec::new();
        };
        if palette.dismissed || !self.input.starts_with('/') {
            return Vec::new();
        }
        let nodes = crate::ui::command::node_at_path(&palette.path)
            .map_or(crate::ui::command::COMMAND_TREE, |node| node.children())
            .iter()
            .collect::<Vec<_>>();
        let prefix = self.palette_prefix();
        nodes
            .into_iter()
            .filter(|command| command.name().starts_with(prefix))
            .collect()
    }

    fn palette_prefix(&self) -> &str {
        let text = self.input.strip_prefix('/').unwrap_or_default();
        if self.palette.as_ref().is_some_and(|p| !p.path.is_empty()) {
            text.split_once(' ')
                .map_or("", |(_, rest)| rest.trim_start())
        } else {
            text.trim_start()
        }
    }

    /// Move the palette selection up (wrap-around). No-op when closed.
    pub fn palette_up(&mut self) {
        if self.palette.is_none() {
            return;
        }
        let count = self.palette_candidates().len();
        if count == 0 {
            return;
        }
        let palette = self.palette.as_mut().expect("guarded above");
        palette.selected = (palette.selected + count - 1) % count;
    }

    /// Move the palette selection down (wrap-around). No-op when closed.
    pub fn palette_down(&mut self) {
        if self.palette.is_none() {
            return;
        }
        let count = self.palette_candidates().len();
        if count == 0 {
            return;
        }
        let palette = self.palette.as_mut().expect("guarded above");
        palette.selected = (palette.selected + 1) % count;
    }

    /// Close the palette. No-op when already closed.
    pub fn palette_dismiss(&mut self) {
        if let Some(palette) = self.palette.as_mut() {
            palette.dismissed = true;
        }
    }

    /// The currently selected command, if the palette is open and the selection
    /// indexes a candidate.
    pub fn palette_selected_command(&self) -> Option<&'static CommandNode> {
        let palette = self.palette.as_ref()?;
        self.palette_candidates().get(palette.selected).copied()
    }

    pub fn palette_selected_group(&self) -> Option<&'static CommandNode> {
        let command = self.palette_selected_command()?;
        command.is_group().then_some(command)
    }

    pub fn palette_enter(&mut self) -> bool {
        let Some(command) = self.palette_selected_command() else {
            return false;
        };
        if !command.is_group() {
            return false;
        }
        self.input = format!("/{name} ", name = command.name());
        self.palette = Some(PaletteState {
            path: vec![command.name()],
            selected: 0,
            dismissed: false,
        });
        true
    }

    pub fn palette_left(&mut self) -> bool {
        let Some(palette) = self.palette.as_mut() else {
            return false;
        };
        if palette.path.is_empty() {
            return false;
        }
        palette.path.clear();
        palette.selected = 0;
        palette.dismissed = false;
        self.input = "/".to_string();
        true
    }

    /// Apply a command effect the screen owns (`SetLayout`). `SetTheme`, expand,
    /// and quit are not owned here — the controller/registry handles them.
    /// Returns whether the layout actually changed.
    pub fn apply_effect(&mut self, effect: &CommandEffect) -> bool {
        match effect {
            CommandEffect::SetLayout(layout) if self.layout != *layout => {
                self.layout = *layout;
                true
            }
            _ => false, // theme, expand, and quit are not owned by the screen
        }
    }

    /// Reconcile `palette` with the current input so state can't drift. Called
    /// from every input mutation. All `selected` clamping lives here, never in
    /// key handlers.
    fn refresh_palette(&mut self) {
        if !self.input.starts_with('/') {
            self.palette = None;
            return;
        }
        if let Some(palette) = self.palette.as_mut()
            && palette.dismissed
        {
            palette.dismissed = false;
        }
        let desired_path = if self.input.starts_with("/theme ") {
            vec!["theme"]
        } else if self.input.starts_with("/layout ") {
            vec!["layout"]
        } else {
            Vec::new()
        };
        if let Some(palette) = self.palette.as_mut()
            && palette.path != desired_path
        {
            palette.path = desired_path.clone();
            palette.selected = 0;
        }
        let count = self.palette_candidates().len();
        let should_open = self.palette.is_none();
        if should_open {
            self.palette = Some(PaletteState {
                path: desired_path,
                selected: 0,
                dismissed: false,
            });
            return;
        }
        let palette = self.palette.as_mut().expect("palette opened above");
        palette.selected = if count == 0 {
            0
        } else {
            palette.selected.min(count - 1)
        };
    }

    pub fn submit_input(&mut self) -> Option<String> {
        if self.input.is_empty() {
            return None;
        }

        let input = std::mem::take(&mut self.input);
        self.palette = None;
        self.cement(LiveContent::Echo(input.clone()));
        self.live = LiveContent::Spinner {
            label: "Thinking".to_string(),
        };
        self.busy = true;
        Some(input)
    }

    pub fn cancel(&mut self) {
        // Deliberately discards live content without cementing: cancel is the
        // user saying "never mind", unlike `on_error` where the partial work
        // is preserved.
        self.live = LiveContent::Empty;
        self.busy = false;
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    pub fn toggle_mode(&mut self) {
        self.mode = self.mode.toggle();
    }

    pub fn cycle_layout(&mut self) {
        self.layout = self.layout.cycle();
    }

    pub fn tick(&mut self) {
        if self.busy {
            self.tick = self.tick.wrapping_add(1);
        }
    }

    pub fn on_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextChunk(chunk) => self.on_text_chunk(chunk),
            AgentEvent::ReasoningChunk(chunk) => self.on_reasoning_chunk(chunk),
            AgentEvent::ToolStarted { name, args, .. } => self.on_tool_started(name, args),
            AgentEvent::ToolResult { output, status, .. } => self.on_tool_result(output, status),
            AgentEvent::StreamUsage {
                input_tokens,
                output_tokens,
            } => self.on_usage(input_tokens, output_tokens),
            AgentEvent::TurnComplete => self.on_turn_complete(),
            AgentEvent::Error(message) => self.on_error(message),
        }
    }

    pub fn on_text_chunk(&mut self, chunk: String) {
        match &mut self.live {
            LiveContent::Markdown(text) => text.push_str(&chunk),
            _ if chunk.trim().is_empty() => {}
            _ => {
                self.cement_live();
                self.live = LiveContent::Markdown(chunk);
            }
        }
        self.busy = true;
    }

    pub fn on_reasoning_chunk(&mut self, chunk: String) {
        match &mut self.live {
            LiveContent::Reasoning(text) => text.push_str(&chunk),
            _ => {
                self.cement_live();
                self.live = LiveContent::Reasoning(chunk);
            }
        }
        self.busy = true;
    }

    pub fn on_tool_started(&mut self, name: String, args: String) {
        self.cement_live();
        self.live = LiveContent::ToolRunning { name, args };
        self.busy = true;
    }

    pub fn on_tool_result(&mut self, output: String, status: ToolStatus) {
        let completed = match std::mem::replace(&mut self.live, LiveContent::Empty) {
            LiveContent::ToolRunning { name, args } => Some(LiveContent::ToolComplete {
                name,
                args,
                output,
                status,
            }),
            other => {
                self.live = other;
                None
            }
        };

        if let Some(content) = completed {
            self.cement(content);
        }
        self.live = LiveContent::Spinner {
            label: "Thinking".to_string(),
        };
        self.busy = true;
    }

    pub fn on_turn_complete(&mut self) {
        self.cement_live();
        self.live = LiveContent::Empty;
        self.busy = false;
    }

    pub fn on_error(&mut self, message: String) {
        // Cement the partially-streamed content before replacing it with the
        // error: the partial answer is preserved in the transcript, and the
        // live region does not shrink mid-stream (which made the input box
        // visibly jump up and back down).
        self.cement_live();
        self.live = LiveContent::Error(message);
        self.busy = false;
    }

    pub fn on_usage(&mut self, input_tokens: u32, output_tokens: u32) {
        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(output_tokens);
    }

    /// Expand the most recent truncated `ToolComplete` that does NOT already
    /// have an expansion companion (output exceeding `MAX_TOOL_BODY_LINES`) by
    /// cementing a NEW `ToolExpanded` item that clones its name/args/full
    /// output. Repeated calls cycle to progressively older truncated tools.
    /// Returns `false` (no-op, no cement, no status flash) when nothing
    /// truncated is left unexpanded — the caller stays silent.
    pub fn expand_latest_tool(&mut self) -> bool {
        let item = self
            .truncated_tools()
            .into_iter()
            .rev()
            .find(|item| !self.expanded_tools.contains(&item.id));
        let Some(item) = item else {
            return false;
        };
        let id = item.id;
        let LiveContent::ToolComplete {
            name, args, output, ..
        } = &item.content
        else {
            return false;
        };
        self.cement(LiveContent::ToolExpanded {
            name: name.clone(),
            args: args.clone(),
            output: output.clone(),
        });
        self.expanded_tools.insert(id);
        true
    }

    /// Expand the n-th (1-based) truncated `ToolComplete` in chronological
    /// order, for `/expand <n>`. Unconditional selection: `/expand 1` twice
    /// appends a second companion (explicit is explicit). The target id is
    /// still recorded so a later `ctrl+o` won't re-pick it. Returns `false`
    /// (silent no-op) for `n == 0` or an out-of-range ordinal.
    pub fn expand_tool(&mut self, n: usize) -> bool {
        if n == 0 {
            return false;
        }
        let truncated = self.truncated_tools();
        let Some(item) = truncated.get(n - 1) else {
            return false;
        };
        let id = item.id;
        let LiveContent::ToolComplete {
            name, args, output, ..
        } = &item.content
        else {
            return false;
        };
        self.cement(LiveContent::ToolExpanded {
            name: name.clone(),
            args: args.clone(),
            output: output.clone(),
        });
        self.expanded_tools.insert(id);
        true
    }

    /// Truncated `ToolComplete` cemented items in chronological order: those
    /// whose `output` exceeds `MAX_TOOL_BODY_LINES`. The renderer prefixes each
    /// with a `#n` ordinal computed from this ordering, keeping `/expand <n>`
    /// discoverable.
    fn truncated_tools(&self) -> Vec<&CementedItem> {
        self.cemented
            .iter()
            .filter(|item| {
                matches!(
                    &item.content,
                    LiveContent::ToolComplete { output, .. }
                        if output.lines().count() > MAX_TOOL_BODY_LINES
                )
            })
            .collect()
    }

    pub fn cement_live(&mut self) {
        let content = std::mem::replace(&mut self.live, LiveContent::Empty);
        if !matches!(content, LiveContent::Empty | LiveContent::Spinner { .. }) {
            self.cement(content);
        }
    }

    fn cement(&mut self, content: LiveContent) {
        self.cemented.push(CementedItem {
            id: self.next_cement_id,
            content,
        });
        self.next_cement_id = self.next_cement_id.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CementedItem, CommandEffect, LiveContent, MAX_TOOL_BODY_LINES, Mode, Screen, UiLayout,
    };
    use pluto_engine::agent::{AgentEvent, ToolStatus};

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

    #[test]
    fn mode_toggles_between_plan_and_build() {
        let mut screen = Screen::new();
        assert_eq!(screen.mode, Mode::Build);
        screen.toggle_mode();
        assert_eq!(screen.mode, Mode::Plan);
        screen.toggle_mode();
        assert_eq!(screen.mode, Mode::Build);
    }

    #[test]
    fn phase_switch_cements_previous_content() {
        let mut screen = Screen::new();
        screen.on_text_chunk("answer".to_string());
        screen.on_reasoning_chunk("reason".to_string());

        assert_eq!(screen.live, LiveContent::Reasoning("reason".to_string()));
        assert_eq!(
            screen.cemented[0].content,
            LiveContent::Markdown("answer".to_string())
        );
    }

    #[test]
    fn leading_whitespace_only_text_does_not_split_reasoning_from_the_answer() {
        let mut screen = Screen::new();
        screen.on_reasoning_chunk("reasoning".to_string());
        screen.on_text_chunk("    \n\t\n  \n".to_string());

        assert!(screen.cemented.is_empty());
        assert_eq!(screen.live, LiveContent::Reasoning("reasoning".to_string()));

        screen.on_text_chunk("A real answer starts here.".to_string());
        assert_eq!(screen.cemented.len(), 1);
        assert_eq!(
            screen.cemented[0].content,
            LiveContent::Reasoning("reasoning".to_string())
        );
        assert_eq!(
            screen.live,
            LiveContent::Markdown("A real answer starts here.".to_string())
        );
    }

    #[test]
    fn submitting_input_cements_echo_and_starts_spinner() {
        let mut screen = Screen::new();
        screen.input = "ls".to_string();

        assert_eq!(screen.submit_input().as_deref(), Some("ls"));
        assert_eq!(
            screen.cemented[0].content,
            LiveContent::Echo("ls".to_string())
        );
        assert_eq!(
            screen.live,
            LiveContent::Spinner {
                label: "Thinking".to_string()
            }
        );
        assert!(screen.is_busy());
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

        assert_eq!(screen.cemented.len(), 1);
        assert!(matches!(
            screen.cemented[0].content,
            LiveContent::ToolComplete { .. }
        ));
        assert_eq!(
            screen.live,
            LiveContent::Spinner {
                label: "Thinking".to_string()
            }
        );
    }

    // -----------------------------------------------------------------------
    // Slash-command palette (docs/UI_SLASH_PALETTE_PLAN.md). Registry,
    // open/close on `/`, prefix filtering, selection wrap, clamping, and the
    // `Enter` effect precedence.
    // -----------------------------------------------------------------------

    fn push_all(screen: &mut Screen, text: &str) {
        for character in text.chars() {
            screen.push_char(character);
        }
    }

    #[test]
    fn palette_opens_on_slash_and_closes_on_backspace() {
        let mut screen = Screen::new();
        assert_eq!(screen.palette(), None);
        screen.push_char('/');
        assert!(screen.palette().is_some());
        // Bare `/` lists top-level groups and standalone commands.
        assert_eq!(screen.palette_candidates().len(), 4);
        screen.pop_char();
        assert_eq!(screen.palette(), None);
    }

    #[test]
    fn palette_filters_by_prefix() {
        let mut screen = Screen::new();
        push_all(&mut screen, "/theme d");
        let candidates: Vec<&str> = screen
            .palette_candidates()
            .iter()
            .map(|command| command.name())
            .collect();
        assert_eq!(candidates, vec!["dracula"]);
    }

    #[test]
    fn palette_enters_and_leaves_groups() {
        let mut screen = Screen::new();
        screen.push_char('/');
        assert_eq!(
            screen
                .palette_candidates()
                .iter()
                .map(|c| c.name())
                .collect::<Vec<_>>(),
            vec!["theme", "layout", "expand", "quit"]
        );
        assert!(screen.palette_enter());
        assert_eq!(screen.input_chars(), "/theme ");
        assert_eq!(screen.palette().unwrap().path, vec!["theme"]);
        assert_eq!(screen.palette_candidates().len(), 13);
        assert!(screen.palette_left());
        assert_eq!(screen.input_chars(), "/");
        assert!(screen.palette().unwrap().path.is_empty());
    }

    #[test]
    fn palette_dismissal_preserves_input_and_reopens_on_mutation() {
        let mut screen = Screen::new();
        push_all(&mut screen, "/theme ");
        screen.palette_dismiss();
        assert_eq!(screen.input_chars(), "/theme ");
        assert_eq!(screen.palette_candidates().len(), 0);
        screen.push_char('d');
        assert_eq!(screen.palette_candidates().len(), 1);
        assert_eq!(screen.palette().unwrap().path, vec!["theme"]);
    }

    #[test]
    fn palette_up_down_wraps_around() {
        let mut screen = Screen::new();
        screen.push_char('/');
        let count = screen.palette_candidates().len();
        assert_eq!(screen.palette().unwrap().selected, 0);
        screen.palette_down();
        assert_eq!(screen.palette().unwrap().selected, 1);
        screen.palette_up();
        assert_eq!(screen.palette().unwrap().selected, 0);
        // Down past the last row wraps to the first.
        for _ in 0..count {
            screen.palette_down();
        }
        assert_eq!(screen.palette().unwrap().selected, 0);
        // Up from the first row wraps to the last.
        screen.palette_up();
        assert_eq!(screen.palette().unwrap().selected, count - 1);
    }

    #[test]
    fn palette_clamps_selection_when_filter_shrinks() {
        let mut screen = Screen::new();
        screen.push_char('/');
        screen.palette_down();
        screen.palette_down();
        assert_eq!(screen.palette().unwrap().selected, 2);
        // Narrowing the filter to a single candidate clamps the selection to it.
        push_all(&mut screen, "theme d");
        assert_eq!(screen.palette_candidates().len(), 1);
        assert_eq!(screen.palette().unwrap().selected, 0);
    }

    #[test]
    fn palette_reducers_are_noops_when_closed() {
        let mut screen = Screen::new();
        screen.palette_up();
        screen.palette_down();
        screen.palette_dismiss();
        assert_eq!(screen.palette(), None);
        assert_eq!(screen.palette_selected_command(), None);
    }

    #[test]
    fn palette_dismiss_closes() {
        let mut screen = Screen::new();
        screen.push_char('/');
        assert!(screen.palette().is_some());
        screen.palette_dismiss();
        assert!(screen.palette().is_some_and(|palette| palette.dismissed));
    }

    #[test]
    fn submitting_input_clears_an_open_palette() {
        let mut screen = Screen::new();
        screen.push_char('/');
        assert!(screen.palette().is_some());
        screen.submit_input();
        assert_eq!(screen.palette(), None);
    }

    #[test]
    fn apply_layout_effect_changes_layout() {
        let mut screen = Screen::new();
        let zen = CommandEffect::SetLayout(UiLayout::Zen);
        assert!(screen.apply_effect(&zen));
        assert_eq!(screen.layout, UiLayout::Zen);
        // Applying the same layout reports no change.
        assert!(!screen.apply_effect(&zen));
    }

    #[test]
    fn apply_theme_effect_is_not_applied_by_screen() {
        let mut screen = Screen::new();
        let theme = CommandEffect::SetTheme("light");
        assert!(!screen.apply_effect(&theme));
    }

    // -----------------------------------------------------------------------
    // Tool expansion (docs/UI_TOOL_EXPAND_PLAN.md): truncation + append-only
    // expansion. Expansion cements a new ToolExpanded item and never mutates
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
        CementedItem {
            id,
            content: LiveContent::ToolComplete {
                name: "bash".to_string(),
                args: "long".to_string(),
                output: output.to_string(),
                status: ToolStatus::Ok,
            },
        }
    }

    #[test]
    fn expand_latest_returns_false_when_nothing_truncated() {
        let mut screen = Screen::new();
        screen.cemented.push(truncated_tool(1, "short\noutput"));
        screen.cemented.push(truncated_tool(2, "also short"));
        assert!(!screen.expand_latest_tool());
        assert_eq!(screen.cemented.len(), 2, "no-op must not cement");
    }

    #[test]
    fn expand_latest_cements_the_most_recent_truncated_tool() {
        let mut screen = Screen::new();
        screen
            .cemented
            .push(truncated_tool(1, &long_tool_output("first")));
        screen
            .cemented
            .push(truncated_tool(2, &long_tool_output("second")));
        assert!(screen.expand_latest_tool());
        assert_eq!(screen.cemented.len(), 3);
        match &screen.cemented[2].content {
            LiveContent::ToolExpanded { name, output, .. } => {
                assert_eq!(name, "bash");
                assert_eq!(output, &long_tool_output("second"));
            }
            other => panic!("expected ToolExpanded, got {other:?}"),
        }
    }

    #[test]
    fn expand_tool_picks_the_nth_truncated_tool() {
        let mut screen = Screen::new();
        screen
            .cemented
            .push(truncated_tool(1, &long_tool_output("first")));
        screen.cemented.push(truncated_tool(2, "small"));
        screen
            .cemented
            .push(truncated_tool(3, &long_tool_output("third")));

        // n is 1-based in chronological order: #2 skips the small tool.
        assert!(screen.expand_tool(2));
        assert_eq!(screen.cemented.len(), 4);
        match &screen.cemented[3].content {
            LiveContent::ToolExpanded { output, .. } => {
                assert_eq!(output, &long_tool_output("third"));
            }
            other => panic!("expected ToolExpanded, got {other:?}"),
        }

        // n == 0 and out-of-range ordinals are silent no-ops.
        assert!(!screen.expand_tool(0));
        assert!(!screen.expand_tool(9));
        assert_eq!(screen.cemented.len(), 4);
    }

    #[test]
    fn expansion_uses_normal_cement_ids() {
        let mut screen = Screen::new();
        screen
            .cemented
            .push(truncated_tool(1, &long_tool_output("tag")));
        let base = screen.next_cement_id;
        assert!(screen.expand_latest_tool());
        assert_eq!(screen.cemented.last().unwrap().id, base);
        assert_eq!(screen.next_cement_id, base + 1);
    }

    #[test]
    fn expand_latest_cycles_to_older_tools_on_repeat() {
        let mut screen = Screen::new();
        screen
            .cemented
            .push(truncated_tool(1, &long_tool_output("first")));
        screen
            .cemented
            .push(truncated_tool(2, &long_tool_output("second")));
        screen
            .cemented
            .push(truncated_tool(3, &long_tool_output("third")));

        // Repeated ctrl+o expands newest → older → oldest, never duplicating.
        assert!(screen.expand_latest_tool());
        assert!(matches!(
            &screen.cemented[3].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("third")
        ));
        assert!(screen.expand_latest_tool());
        assert!(matches!(
            &screen.cemented[4].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("second")
        ));
        assert!(screen.expand_latest_tool());
        assert!(matches!(
            &screen.cemented[5].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("first")
        ));

        // All three expanded: further ctrl+o is a silent no-op.
        assert!(!screen.expand_latest_tool());
        assert_eq!(screen.cemented.len(), 6);
    }

    #[test]
    fn explicit_expand_is_unconditional_but_records_the_id() {
        let mut screen = Screen::new();
        screen
            .cemented
            .push(truncated_tool(1, &long_tool_output("first")));
        screen
            .cemented
            .push(truncated_tool(2, &long_tool_output("second")));

        // Explicit /expand 1 twice appends twice — explicit is explicit.
        assert!(screen.expand_tool(1));
        assert!(screen.expand_tool(1));
        assert_eq!(screen.cemented.len(), 4);
        assert!(matches!(
            &screen.cemented[2].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("first")
        ));
        assert!(matches!(
            &screen.cemented[3].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("first")
        ));

        // The recorded ids make ctrl+o pick the never-expanded tool.
        assert!(screen.expand_latest_tool());
        assert!(matches!(
            &screen.cemented[4].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("second")
        ));
        assert!(!screen.expand_latest_tool());
        assert_eq!(screen.cemented.len(), 5);
    }
}
