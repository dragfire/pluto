use std::collections::{HashMap, HashSet};

use crate::ui::command::{
    CommandId, CommandParseError, CommandPath, CommandRegistry, CompletionItem,
};
use pluto_engine::agent::{AgentEvent, ToolStatus};
use pluto_engine::store::{Message as StoredMessage, Role};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveContent {
    Empty,
    Spinner {
        label: String,
    },
    Markdown(String),
    Reasoning(String),
    ToolComplete {
        name: String,
        args: String,
        output: String,
        status: ToolStatus,
    },
    /// A user-requested full re-render of a previously truncated tool's output
    /// (see `Screen::expand_latest` / `Screen::expand_tool`). Always
    /// cemented as a NEW item — the truncated `ToolComplete` original is never
    /// mutated. Its body renders in both layouts (explicit override of zen's
    /// summary-only rule). No `status`: the `↳` header is neutral; the
    /// original summary line already carries ✓/✗.
    ToolExpanded {
        name: String,
        args: String,
        output: String,
    },
    /// A user-requested full re-render of a reasoning block that the scrolling
    /// window clipped (see `Screen::expand_latest`). Cemented as a NEW item
    /// beneath the window, showing the thought from its beginning. Like
    /// `ToolExpanded` it renders in both layouts — an explicit request beats
    /// zen's "no reasoning" rule.
    ReasoningExpanded(String),
    Error(String),
    Echo(String),
}

impl LiveContent {
    /// Whether this is a completed tool whose body exceeds its render budget,
    /// and so carries a `#n` ordinal and an expand hint. The single definition
    /// used by `/expand` selection, ordinal numbering, and the renderer.
    pub(crate) fn is_truncated_tool(&self) -> bool {
        match self {
            LiveContent::ToolComplete { name, output, .. } => {
                crate::ui::toolview::is_truncated(name, output)
            }
            _ => false,
        }
    }

    /// Whether this is a reasoning block the 3-row window can clip, and so a
    /// candidate for `ctrl+o`. The renderer's window is width-dependent and the
    /// model is width-free, so this asks the width-free question the model can
    /// answer soundly: does the text overflow the window even at the narrowest
    /// width a transcript renders at? Wrapping only ever produces fewer rows as
    /// the terminal widens, so a `false` here means "never clipped, at any
    /// width" — never a thought silently stuck behind a key that does nothing.
    pub(crate) fn is_clippable_reasoning(&self) -> bool {
        match self {
            LiveContent::Reasoning(text) => {
                crate::ui::components::transcript::reasoning_may_clip(text)
            }
            _ => false,
        }
    }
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

/// Body-line budgets for a `ToolComplete` item, and the truncation predicate
/// derived from them. Longer bodies are truncated at render time (see
/// `components::transcript::render_tool`); the full output is reachable via
/// `/expand` / `ctrl+o`, which cements a new `ToolExpanded` item. Defined in
/// `toolview`, which owns how a result is laid out, and re-exported here for
/// the existing import sites.
pub use crate::ui::toolview::{MAX_DIFF_BODY_LINES, MAX_TOOL_BODY_LINES};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CementedItem {
    pub(crate) id: u64,
    pub(crate) content: LiveContent,
}

/// Byte offset of the last point in `markdown` that can be cut without
/// changing how either side renders, or `None` when there is no such point.
///
/// Only a blank line qualifies, and only when it is outside a fenced code block
/// and the content resuming after it does not open a list. A blank line inside
/// a fence is ordinary code; a blank line before a list item may be separating
/// the items of one loose list, and cutting there restarts its numbering.
///
/// A trailing blank line is never a boundary: the stream has not yet shown what
/// follows it, and that could be the header of a table whose body would then
/// land on the other side of the cut.
fn paragraph_boundary(markdown: &str) -> Option<usize> {
    let mut fenced = false;
    let mut boundary = None;
    let mut candidate = None;
    let mut offset = 0usize;
    for line in markdown.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            candidate = None;
        } else if trimmed.is_empty() {
            if !fenced {
                // Later blank lines supersede earlier ones: cut as late as
                // possible so the live tail stays small.
                candidate = Some(offset + line.len());
            }
        } else if let Some(at) = candidate.take() {
            // The first content after a blank line is what decides whether that
            // blank line was safe to cut at.
            if !opens_list_item(trimmed) {
                boundary = Some(at);
            }
        }
        offset += line.len();
    }
    boundary
}

/// Whether `line` opens a bulleted or numbered list item.
fn opens_list_item(line: &str) -> bool {
    if ["- ", "* ", "+ "].iter().any(|dash| line.starts_with(dash)) {
        return true;
    }
    line.split_once(". ").is_some_and(|(ordinal, _)| {
        !ordinal.is_empty() && ordinal.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// A dispatched tool call that has not resolved yet.
///
/// Keyed by the engine's call id, because `spawn_tool_task` runs calls
/// concurrently. A single in-flight slot cannot represent that: a second
/// dispatch orphaned the first as a `◌` that never resolved, the first result
/// was cemented under the second call's name and arguments, and the second
/// result — finding nothing to pair with — was discarded silently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunningTool {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) args: String,
}

/// Cursor state for the open slash-command palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteState {
    /// Path of groups (or the command path while selecting an enum value).
    pub path: CommandPath,
    /// Index into the current filtered candidate list.
    pub selected: usize,
    /// Stable row identity retained across filtering and refreshes.
    pub selected_key: Option<CompletionItem>,
    /// Previous index used when the selected key disappears.
    pub index_hint: usize,
    /// Command whose enum values are currently being completed.
    pub argument_command: Option<CommandId>,
    /// True when Esc explicitly hid the palette for the current input.
    pub dismissed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    pub live: LiveContent,
    /// Prompt tokens of the most recent call — how full the model's context
    /// window currently is. Distinct from `input_tokens`, which totals the
    /// session's spend.
    pub context_tokens: u32,
    /// Tool calls dispatched and not yet resolved, in dispatch order. Part of
    /// the live region — a running tool cannot be cemented, since cement is
    /// written to terminal scrollback once and never revised.
    pub(crate) running: Vec<RunningTool>,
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
    command_error: Option<CommandParseError>,
    /// Cement ids of clipped items — truncated tools and clipped reasoning —
    /// that already have an expansion companion (created via `ctrl+o` or
    /// `/expand`). Repeated `ctrl+o` picks the most recent clipped item NOT in
    /// this set, so it walks back through the transcript instead of duplicating
    /// the newest expansion. Explicit `/expand <n>` ignores the set for selection
    /// (explicit is explicit) but still records its target, keeping the
    /// "one companion per tool" rule consistent across both entry points.
    expanded_items: HashSet<u64>,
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
            context_tokens: 0,
            running: Vec::new(),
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
            command_error: None,
            expanded_items: HashSet::new(),
            next_cement_id: 1,
        }
    }

    /// Set the context meter's denominator, resolved at bootstrap from config
    /// or from what the provider reports. A bootstrap-time write like
    /// `apply_config`, never a reducer transition. Zero is ignored: a meter
    /// divided by nothing reports every session as full.
    pub fn set_context_limit(&mut self, tokens: u32) {
        if tokens > 0 {
            self.context_limit = tokens;
        }
    }

    /// Rebuild a transcript from stored messages, newest `limit` blocks kept.
    ///
    /// Only the tail is replayed. The model still receives the whole history —
    /// that is `load_history`'s job — but pushing thousands of rows into
    /// terminal scrollback at launch would bury the prompt the session is
    /// resuming at. Visual replay and model context are deliberately different
    /// lengths.
    ///
    /// A tool result is stored apart from the call that produced it, so the
    /// name and arguments are recovered by matching `tool_call_id` against the
    /// `tool_calls` of the assistant messages seen so far.
    pub fn restore(&mut self, messages: &[StoredMessage], limit: usize) {
        let mut dispatched: HashMap<&str, (&str, &str)> = HashMap::new();
        let mut blocks = Vec::new();
        for message in messages {
            for call in &message.tool_calls {
                dispatched.insert(call.id.as_str(), (&call.name, &call.args));
            }
            let content = match message.role {
                Role::User => LiveContent::Echo(message.content.clone()),
                Role::Assistant if !message.content.trim().is_empty() => {
                    LiveContent::Markdown(message.content.clone())
                }
                // An assistant turn that only issued tool calls has no text of
                // its own; its calls surface as the results below.
                Role::Assistant => continue,
                Role::Tool => {
                    let (name, args) = message
                        .tool_call_id
                        .as_deref()
                        .and_then(|id| dispatched.get(id).copied())
                        .unwrap_or(("tool", ""));
                    LiveContent::ToolComplete {
                        name: name.to_string(),
                        args: args.to_string(),
                        output: message.content.clone(),
                        // Errors are stored as ordinary content, so a restored
                        // result cannot be distinguished as having failed.
                        status: ToolStatus::Ok,
                    }
                }
                Role::System => continue,
            };
            blocks.push(content);
        }
        for content in blocks
            .into_iter()
            .rev()
            .take(limit)
            .rev()
            .collect::<Vec<_>>()
        {
            self.cement(content);
        }
    }

    #[cfg(test)]
    pub fn push_char(&mut self, c: char) {
        let registry = crate::ui::command::test_registry();
        self.push_char_with_registry(c, &registry);
    }

    pub fn push_char_with_registry(&mut self, c: char, registry: &CommandRegistry) {
        self.input.push(c);
        self.refresh_palette(registry);
    }

    #[cfg(test)]
    pub fn pop_char(&mut self) {
        let registry = crate::ui::command::test_registry();
        self.pop_char_with_registry(&registry);
    }

    pub fn pop_char_with_registry(&mut self, registry: &CommandRegistry) {
        self.input.pop();
        self.refresh_palette(registry);
    }

    /// Replace the whole input buffer and reconcile the palette state. Central
    /// entry point for completing a command or injecting text (paste/controller).
    #[cfg(test)]
    pub fn set_input(&mut self, input: impl Into<String>) {
        let registry = crate::ui::command::test_registry();
        self.set_input_with_registry(input, &registry);
    }

    pub fn set_input_with_registry(
        &mut self,
        input: impl Into<String>,
        registry: &CommandRegistry,
    ) {
        self.input = input.into();
        self.refresh_palette(registry);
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
        self.command_error = None;
    }

    /// Open palette state. Returns `None` when the palette is closed.
    pub fn palette(&self) -> Option<PaletteState> {
        self.palette.clone()
    }

    /// The currently matching entries at the active group path, or `[]` when
    /// the palette is dismissed or nothing matches. The typed prefix is
    /// matched against root names or submenu leaf slugs.
    #[cfg(test)]
    pub fn palette_candidates(&self) -> Vec<CompletionItem> {
        let registry = crate::ui::command::test_registry();
        self.palette_candidates_with_registry(&registry)
    }

    pub fn palette_candidates_with_registry(
        &self,
        registry: &CommandRegistry,
    ) -> Vec<CompletionItem> {
        let Some(palette) = self.palette.as_ref() else {
            return Vec::new();
        };
        if palette.dismissed || !self.input.starts_with('/') {
            return Vec::new();
        }
        let prefix = self.palette_prefix();
        palette.argument_command.as_ref().map_or_else(
            || registry.completion(&palette.path, prefix),
            |command| registry.argument_values(command, prefix),
        )
    }

    fn palette_prefix(&self) -> &str {
        let text = self.input.strip_prefix('/').unwrap_or_default();
        let path_len = self
            .palette
            .as_ref()
            .map_or(0, |palette| palette.path.segment_count());
        text.split_whitespace().nth(path_len).unwrap_or("")
    }

    /// Move the palette selection up (wrap-around). No-op when closed.
    #[cfg(test)]
    pub fn palette_up(&mut self) {
        let registry = crate::ui::command::test_registry();
        self.palette_up_with_registry(&registry);
    }

    pub fn palette_up_with_registry(&mut self, registry: &CommandRegistry) {
        if self.palette.is_none() {
            return;
        }
        let count = self.palette_candidates_with_registry(registry).len();
        if count == 0 {
            return;
        }
        let selected = (self.palette.as_ref().expect("guarded above").selected + count - 1) % count;
        let selected_key = self
            .palette_candidates_with_registry(registry)
            .get(selected)
            .cloned();
        let palette = self.palette.as_mut().expect("guarded above");
        palette.index_hint = selected;
        palette.selected = selected;
        palette.selected_key = selected_key;
    }

    /// Move the palette selection down (wrap-around). No-op when closed.
    #[cfg(test)]
    pub fn palette_down(&mut self) {
        let registry = crate::ui::command::test_registry();
        self.palette_down_with_registry(&registry);
    }

    pub fn palette_down_with_registry(&mut self, registry: &CommandRegistry) {
        if self.palette.is_none() {
            return;
        }
        let count = self.palette_candidates_with_registry(registry).len();
        if count == 0 {
            return;
        }
        let selected = (self.palette.as_ref().expect("guarded above").selected + 1) % count;
        let selected_key = self
            .palette_candidates_with_registry(registry)
            .get(selected)
            .cloned();
        let palette = self.palette.as_mut().expect("guarded above");
        palette.index_hint = selected;
        palette.selected = selected;
        palette.selected_key = selected_key;
    }

    /// Close the palette. No-op when already closed.
    pub fn palette_dismiss(&mut self) {
        if let Some(palette) = self.palette.as_mut() {
            palette.dismissed = true;
        }
    }

    /// The currently selected command, if the palette is open and the selection
    /// indexes a candidate.
    pub fn palette_selected_item(&self, registry: &CommandRegistry) -> Option<CompletionItem> {
        let palette = self.palette.as_ref()?;
        self.palette_candidates_with_registry(registry)
            .get(palette.selected)
            .cloned()
    }

    #[cfg(test)]
    pub fn palette_enter(&mut self) -> bool {
        let registry = crate::ui::command::test_registry();
        self.palette_enter_with_registry(&registry)
    }

    pub fn palette_enter_with_registry(&mut self, registry: &CommandRegistry) -> bool {
        let Some(item) = self.palette_selected_item(registry) else {
            return false;
        };
        match item {
            CompletionItem::Group(group) => {
                let descriptor = registry.group(&group).expect("completion group exists");
                self.input = format!("{} ", descriptor.path().display());
                self.palette = Some(PaletteState {
                    path: descriptor.path().clone(),
                    selected: 0,
                    selected_key: None,
                    index_hint: 0,
                    argument_command: None,
                    dismissed: false,
                });
                true
            }
            CompletionItem::Command(command) => {
                let descriptor = registry
                    .command(&command)
                    .expect("completion command exists");
                if matches!(
                    descriptor.schema(),
                    crate::ui::command::ArgumentSchema::Enum(_)
                ) {
                    self.input = format!("{} ", descriptor.path().display());
                    self.palette = Some(PaletteState {
                        path: descriptor.path().clone(),
                        selected: 0,
                        selected_key: None,
                        index_hint: 0,
                        argument_command: Some(command),
                        dismissed: false,
                    });
                    true
                } else {
                    false
                }
            }
            CompletionItem::ArgumentValue { .. } => false,
        }
    }

    #[cfg(test)]
    pub fn palette_left(&mut self) -> bool {
        let registry = crate::ui::command::test_registry();
        self.palette_left_with_registry(&registry)
    }

    pub fn palette_left_with_registry(&mut self, registry: &CommandRegistry) -> bool {
        let Some(palette) = self.palette.as_mut() else {
            return false;
        };
        if palette.path.is_root() {
            return false;
        }
        let old = palette.path.clone();
        let Some(parent) = old.parent() else {
            return false;
        };
        palette.path = parent;
        palette.argument_command = None;
        palette.selected = 0;
        palette.index_hint = 0;
        palette.selected_key = None;
        palette.dismissed = false;
        self.input = if palette.path.is_root() {
            "/".to_string()
        } else {
            format!("{} ", palette.path.display())
        };
        self.refresh_palette(registry);
        true
    }

    pub fn set_command_error(&mut self, error: CommandParseError) {
        self.command_error = Some(error);
        if let Some(palette) = self.palette.as_mut() {
            palette.dismissed = false;
        }
    }
    pub fn command_error(&self) -> Option<&CommandParseError> {
        self.command_error.as_ref()
    }
    pub fn clear_command_error(&mut self) {
        self.command_error = None;
    }
    pub fn set_layout(&mut self, layout: UiLayout) -> bool {
        if self.layout == layout {
            false
        } else {
            self.layout = layout;
            true
        }
    }

    /// Reconcile `palette` with the current input so state can't drift. Called
    /// from every input mutation. All `selected` clamping lives here, never in
    /// key handlers.
    fn refresh_palette(&mut self, registry: &CommandRegistry) {
        self.command_error = None;
        if !self.input.starts_with('/') {
            self.palette = None;
            return;
        }
        let words = self.input[1..].split_whitespace().collect::<Vec<_>>();
        let trailing_space = self.input.chars().last().is_some_and(char::is_whitespace);
        let mut desired_path = CommandPath::root();
        let mut argument_command = None;
        for length in (1..=words.len()).rev() {
            if let Some(command) = registry.commands().iter().find(|command| {
                command.path().starts_with(&words[..length])
                    && command.path().segment_count() == length
            }) {
                if matches!(
                    command.schema(),
                    crate::ui::command::ArgumentSchema::Enum(_)
                ) && (trailing_space || words.len() > length)
                {
                    desired_path = command.path().clone();
                    argument_command = Some(command.id().clone());
                }
                break;
            }
            if let Some(group) = registry.groups().iter().find(|group| {
                group.path().starts_with(&words[..length]) && group.path().segment_count() == length
            }) {
                if trailing_space {
                    desired_path = group.path().clone();
                }
                break;
            }
        }
        let old_selected = self
            .palette
            .as_ref()
            .and_then(|palette| palette.selected_key.clone());
        let old_hint = self
            .palette
            .as_ref()
            .map_or(0, |palette| palette.index_hint);
        if let Some(palette) = self.palette.as_mut()
            && palette.path != desired_path
        {
            palette.path = desired_path.clone();
            palette.argument_command = argument_command.clone();
            palette.selected = 0;
            palette.selected_key = None;
        }
        if let Some(palette) = self.palette.as_mut() {
            palette.argument_command = argument_command.clone();
            palette.dismissed = false;
        }
        let count = self.palette_candidates_with_registry(registry).len();
        let should_open = self.palette.is_none();
        if should_open {
            self.palette = Some(PaletteState {
                path: desired_path,
                selected: 0,
                selected_key: None,
                index_hint: 0,
                argument_command,
                dismissed: false,
            });
            return;
        }
        let candidates = self.palette_candidates_with_registry(registry);
        let selected = old_selected
            .and_then(|key| candidates.iter().position(|candidate| candidate == &key))
            .unwrap_or_else(|| old_hint.min(count.saturating_sub(1)));
        let selected_key = candidates.get(selected).cloned();
        let palette = self.palette.as_mut().expect("palette opened above");
        palette.selected = selected;
        palette.index_hint = selected;
        palette.selected_key = selected_key;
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
            AgentEvent::ToolStarted { id, name, args } => self.on_tool_started(id, name, args),
            AgentEvent::ToolResult {
                id,
                name,
                output,
                status,
            } => self.on_tool_result(&id, name, output, status),
            AgentEvent::StreamUsage {
                input_tokens,
                output_tokens,
            } => self.on_usage(input_tokens, output_tokens),
            AgentEvent::TurnComplete => self.on_turn_complete(),
            AgentEvent::TurnCancelled => self.on_turn_complete(),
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

    pub fn on_tool_started(&mut self, id: String, name: String, args: String) {
        // Any streamed text preceding the dispatch belongs above it.
        self.cement_live();
        self.live = LiveContent::Empty;
        self.running.push(RunningTool { id, name, args });
        self.busy = true;
    }

    /// Resolve the dispatch matching `id` and cement it as a completed tool.
    ///
    /// The result is cemented with the *dispatch's* name and arguments, not the
    /// most recent ones, so concurrent calls stay paired with what they asked
    /// for. A result whose id matches nothing still cements — under the name
    /// the event carries, with no arguments — because losing output is worse
    /// than showing it without its arguments.
    pub fn on_tool_result(&mut self, id: &str, name: String, output: String, status: ToolStatus) {
        let dispatched = self
            .running
            .iter()
            .position(|tool| tool.id == id)
            .map(|index| self.running.remove(index));
        let (name, args) = match dispatched {
            Some(tool) => (tool.name, tool.args),
            None => (name, String::new()),
        };
        // Text streamed while the tool ran started earlier, so it cements first.
        self.cement_live();
        self.cement(LiveContent::ToolComplete {
            name,
            args,
            output,
            status,
        });
        // The spinner is the "waiting on the model" state; while other calls are
        // still in flight their `◌` rows already say what is happening.
        self.live = if self.running.is_empty() {
            LiveContent::Spinner {
                label: "Thinking".to_string(),
            }
        } else {
            LiveContent::Empty
        };
        self.busy = true;
    }

    pub fn on_turn_complete(&mut self) {
        self.cement_live();
        // A cancelled turn abandons its in-flight calls; dropping them here is
        // what stops their `◌` rows outliving the turn as permanent ghosts.
        self.running.clear();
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
        // A provider reports the prompt size of *this* call, which already
        // contains the whole conversation so far. Summing those double-counts
        // every earlier turn, so the running totals answer "what has this
        // session cost" while the latest value alone answers "how full is the
        // window" — the meter was showing the sum and reached 111% of a limit
        // that occupancy cannot exceed.
        self.context_tokens = input_tokens;
        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(output_tokens);
    }

    /// Expand the most recent clipped block that does NOT already have an
    /// expansion companion — a truncated `ToolComplete` (output exceeding
    /// `MAX_TOOL_BODY_LINES`) or a reasoning block the 3-row window can clip —
    /// by cementing a NEW `ToolExpanded` / `ReasoningExpanded` item holding the
    /// full content. Tools and thinking share one key and one ordering: `ctrl+o`
    /// means "show me all of the last thing I could only partly see", and
    /// repeated presses walk backwards through the transcript.
    ///
    /// Returns `false` (no-op, no cement, no status flash) when nothing clipped
    /// is left unexpanded — the caller stays silent.
    pub fn expand_latest(&mut self) -> bool {
        let item = self.cemented.iter().rev().find(|item| {
            !self.expanded_items.contains(&item.id)
                && (item.content.is_truncated_tool() || item.content.is_clippable_reasoning())
        });
        let Some(item) = item else {
            return false;
        };
        let id = item.id;
        let expansion = match &item.content {
            LiveContent::ToolComplete {
                name, args, output, ..
            } => LiveContent::ToolExpanded {
                name: name.clone(),
                args: args.clone(),
                output: output.clone(),
            },
            LiveContent::Reasoning(text) => LiveContent::ReasoningExpanded(text.clone()),
            _ => return false,
        };
        self.cement(expansion);
        self.expanded_items.insert(id);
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
        self.expanded_items.insert(id);
        true
    }

    /// Truncated `ToolComplete` cemented items in chronological order: those
    /// whose body exceeds the budget for their kind of result (see
    /// `toolview::is_truncated`). The renderer prefixes each with a `#n`
    /// ordinal computed from this ordering, keeping `/expand <n>` discoverable.
    fn truncated_tools(&self) -> Vec<&CementedItem> {
        self.cemented
            .iter()
            .filter(|item| item.content.is_truncated_tool())
            .collect()
    }

    pub fn cement_live(&mut self) {
        let content = std::mem::replace(&mut self.live, LiveContent::Empty);
        if !matches!(content, LiveContent::Empty | LiveContent::Spinner { .. }) {
            self.cement(content);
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
        CementedItem, LiveContent, MAX_TOOL_BODY_LINES, Mode, Screen, UiLayout, paragraph_boundary,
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

    /// Cement is appended to scrollback and never revised, so the overflow
    /// transition may only cut streamed markdown where both halves still render
    /// as they did. Regression: cutting at the byte the stream happened to
    /// reach severed words mid-token and split tables and lists, which the
    /// markdown renderer then re-rendered with duplicated headers and restarted
    /// numbering.
    #[test]
    fn markdown_only_cements_at_a_paragraph_boundary() {
        // The cut lands where the following content begins, so each side is a
        // whole document; `find` states that rather than a hand-counted offset.
        let at = |text: &str, resumes: &str| {
            assert_eq!(
                paragraph_boundary(text),
                Some(text.find(resumes).unwrap()),
                "{text:?} should cut where {resumes:?} begins"
            );
        };
        // A blank line between two paragraphs is a boundary.
        at("one\n\ntwo\n", "two");
        // The last such boundary wins, keeping the live tail short.
        at("a\n\nb\n\nc\n", "c\n");
        // Nothing safe to cut: no blank line at all, or only a trailing one
        // whose following content the stream has not produced yet.
        assert_eq!(paragraph_boundary("still streaming"), None);
        assert_eq!(paragraph_boundary("done\n\n"), None);

        // A blank line inside a fence is code, not a boundary.
        assert_eq!(
            paragraph_boundary("```rust\nlet a = 1;\n\nlet b = 2;\n"),
            None
        );
        // Once the fence closes, the blank line after it is a boundary.
        at("```rust\nlet a = 1;\n\nlet b = 2;\n```\n\nafter\n", "after");

        // A table has no interior blank line, so it is never cut apart.
        let table = "| a | b |\n|---|---|\n| 1 | 2 |\n";
        assert_eq!(paragraph_boundary(table), None);

        // A blank line before a list item may be separating one loose list.
        assert_eq!(paragraph_boundary("intro\n\n1. first\n\n2. second\n"), None);
        assert_eq!(paragraph_boundary("intro\n\n- first\n\n- second\n"), None);
        // A decimal in prose is not a list item.
        at("intro\n\ne.g. a value\n", "e.g.");
    }

    #[test]
    fn overflow_cements_the_settled_prefix_and_keeps_the_rest_live() {
        let mut screen = Screen::new();
        screen.on_text_chunk("settled paragraph\n\n| a | b |\n|---|---|\n| 1 |".to_string());
        screen.cement_live_prefix();

        // The complete paragraph cements; the half-built table stays live.
        match &screen.cemented[..] {
            [item] => assert_eq!(
                item.content,
                LiveContent::Markdown("settled paragraph\n\n".to_string())
            ),
            other => panic!("expected one cemented block, got {other:?}"),
        }
        assert_eq!(
            screen.live,
            LiveContent::Markdown("| a | b |\n|---|---|\n| 1 |".to_string())
        );

        // With nothing safe to cut, cementing is declined rather than forced —
        // the viewport clips instead of corrupting scrollback.
        let before = screen.cemented.len();
        screen.cement_live_prefix();
        assert_eq!(screen.cemented.len(), before);
        assert_eq!(
            screen.live,
            LiveContent::Markdown("| a | b |\n|---|---|\n| 1 |".to_string())
        );
    }

    /// A resumed transcript must pair each stored tool result back with the
    /// call that produced it — they are separate rows, and the name/arguments
    /// live only on the assistant message that issued the call.
    #[test]
    fn restoring_rebuilds_tool_calls_from_their_dispatch() {
        use pluto_engine::providers::{ToolCall, ToolCallId};
        use pluto_engine::store::{Message as StoredMessage, Role};

        let stored = vec![
            StoredMessage {
                role: Role::User,
                content: "find it".into(),
                tool_call_id: None,
                tool_calls: Vec::new(),
            },
            StoredMessage {
                role: Role::Assistant,
                content: "  ".into(),
                tool_call_id: None,
                tool_calls: vec![ToolCall {
                    id: ToolCallId::new("c1".into()),
                    name: "read_file".into(),
                    args: r#"{"absolute_path":"a.rs"}"#.into(),
                }],
            },
            StoredMessage {
                role: Role::Tool,
                content: "file body".into(),
                tool_call_id: Some("c1".into()),
                tool_calls: Vec::new(),
            },
            StoredMessage {
                role: Role::Assistant,
                content: "Here it is.".into(),
                tool_call_id: None,
                tool_calls: Vec::new(),
            },
        ];

        let mut screen = Screen::new();
        screen.restore(&stored, 50);
        let contents: Vec<&LiveContent> =
            screen.cemented.iter().map(|item| &item.content).collect();

        // The text-free assistant turn contributes no block of its own; its
        // call surfaces as the result.
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[0], &LiveContent::Echo("find it".into()));
        match contents[1] {
            LiveContent::ToolComplete {
                name, args, output, ..
            } => {
                assert_eq!(name, "read_file");
                assert_eq!(args, r#"{"absolute_path":"a.rs"}"#);
                assert_eq!(output, "file body");
            }
            other => panic!("expected a completed tool, got {other:?}"),
        }
        assert_eq!(contents[2], &LiveContent::Markdown("Here it is.".into()));
    }

    /// Only the tail is replayed: the model still receives the whole history,
    /// but the terminal must not be buried before the prompt appears.
    #[test]
    fn restoring_keeps_only_the_newest_blocks() {
        use pluto_engine::store::{Message as StoredMessage, Role};
        let stored: Vec<StoredMessage> = (0..30)
            .map(|index| StoredMessage {
                role: Role::User,
                content: format!("turn{index}"),
                tool_call_id: None,
                tool_calls: Vec::new(),
            })
            .collect();

        let mut screen = Screen::new();
        screen.restore(&stored, 5);
        assert_eq!(screen.cemented.len(), 5);
        assert_eq!(
            screen.cemented[0].content,
            LiveContent::Echo("turn25".into())
        );
        assert_eq!(
            screen.cemented[4].content,
            LiveContent::Echo("turn29".into())
        );
    }

    /// Tool calls run concurrently in the engine, so results arrive interleaved
    /// and out of order. Each must cement against the dispatch it belongs to.
    /// Regression: a single in-flight slot orphaned the first `◌` forever,
    /// cemented the first result under the *second* call's arguments, and
    /// dropped the second result without a trace.
    #[test]
    fn concurrent_tools_pair_each_result_with_its_own_dispatch() {
        let mut screen = Screen::new();
        let started = |id: &str, args: &str| AgentEvent::ToolStarted {
            id: id.to_string(),
            name: "read_file".to_string(),
            args: args.to_string(),
        };
        let finished = |id: &str, output: &str| AgentEvent::ToolResult {
            id: id.to_string(),
            name: "read_file".to_string(),
            output: output.to_string(),
            status: ToolStatus::Ok,
        };

        screen.on_event(started("a", "edit.rs"));
        screen.on_event(started("b", "write.rs"));
        assert_eq!(screen.running.len(), 2, "both calls are in flight");
        assert!(screen.cemented.is_empty(), "neither has resolved yet");

        // Resolved in reverse dispatch order, as a slower first call would.
        screen.on_event(finished("b", "WRITE BODY"));
        screen.on_event(finished("a", "EDIT BODY"));

        assert!(screen.running.is_empty(), "no dispatch is left dangling");
        let pairs: Vec<(&str, &str)> = screen
            .cemented
            .iter()
            .map(|item| match &item.content {
                LiveContent::ToolComplete { args, output, .. } => (args.as_str(), output.as_str()),
                other => panic!("expected a completed tool, got {other:?}"),
            })
            .collect();
        assert_eq!(
            pairs,
            vec![("write.rs", "WRITE BODY"), ("edit.rs", "EDIT BODY")],
            "each result carries its own call's arguments, and none was dropped"
        );
    }

    /// A result with no matching dispatch keeps its output rather than being
    /// silently discarded — losing it is worse than showing it bare.
    #[test]
    fn an_unmatched_result_is_still_cemented() {
        let mut screen = Screen::new();
        screen.on_event(AgentEvent::ToolResult {
            id: "ghost".to_string(),
            name: "bash".to_string(),
            output: "orphaned output".to_string(),
            status: ToolStatus::Ok,
        });
        match &screen.cemented[..] {
            [item] => assert!(
                matches!(&item.content, LiveContent::ToolComplete { name, args, output, .. }
                    if name == "bash" && args.is_empty() && output == "orphaned output"),
                "{:?}",
                item.content
            ),
            other => panic!("expected exactly one cemented item, got {other:?}"),
        }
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

    #[test]
    fn palette_state_is_registry_backed() {
        let registry = crate::ui::command::test_registry();
        let mut screen = Screen::new();
        screen.push_char_with_registry('/', &registry);
        assert_eq!(screen.palette_candidates_with_registry(&registry).len(), 4);
        assert!(screen.palette_enter_with_registry(&registry));
        assert_eq!(screen.input_chars(), "/theme ");
        assert_eq!(screen.palette_candidates_with_registry(&registry).len(), 13);
        assert!(screen.palette_left_with_registry(&registry));
        assert_eq!(screen.input_chars(), "/");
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
        assert!(!screen.expand_latest());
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
        assert!(screen.expand_latest());
        assert_eq!(screen.cemented.len(), 3);
        match &screen.cemented[2].content {
            LiveContent::ToolExpanded { name, output, .. } => {
                assert_eq!(name, "bash");
                assert_eq!(output, &long_tool_output("second"));
            }
            other => panic!("expected ToolExpanded, got {other:?}"),
        }
    }

    /// The meter's denominator comes from outside the model, so it defends
    /// itself: zero would report every session as full.
    #[test]
    fn context_limit_ignores_a_zero_window() {
        let mut screen = Screen::new();
        screen.set_context_limit(128_000);
        assert_eq!(screen.context_limit, 128_000);
        screen.set_context_limit(0);
        assert_eq!(screen.context_limit, 128_000);
    }

    /// ctrl+o reaches thinking too: a reasoning block the 3-row window clips
    /// expands to its full text, once, and short thoughts are never offered.
    #[test]
    fn expand_latest_expands_clipped_reasoning_once() {
        let long = (1..=9)
            .map(|n| format!("thought line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut screen = Screen::new();
        screen.cemented.push(CementedItem {
            id: 1,
            content: LiveContent::Reasoning("brief".to_string()),
        });
        screen.cemented.push(CementedItem {
            id: 2,
            content: LiveContent::Reasoning(long.clone()),
        });

        assert!(screen.expand_latest());
        assert_eq!(
            screen.cemented.last().unwrap().content,
            LiveContent::ReasoningExpanded(long)
        );

        // The short block is not clippable, so there is nothing left to expand.
        assert!(!screen.expand_latest());
        assert_eq!(screen.cemented.len(), 3);
    }

    /// One key, one ordering: the newest clipped block wins whether it is a
    /// tool or a thought, and repeats walk backwards.
    #[test]
    fn expand_latest_interleaves_tools_and_reasoning() {
        let long = "reasoning ".repeat(60);
        let mut screen = Screen::new();
        screen
            .cemented
            .push(truncated_tool(1, &long_tool_output("older")));
        screen.cemented.push(CementedItem {
            id: 2,
            content: LiveContent::Reasoning(long.clone()),
        });

        assert!(screen.expand_latest());
        assert_eq!(
            screen.cemented.last().unwrap().content,
            LiveContent::ReasoningExpanded(long)
        );

        assert!(screen.expand_latest());
        assert!(matches!(
            &screen.cemented.last().unwrap().content,
            LiveContent::ToolExpanded { .. }
        ));

        assert!(!screen.expand_latest());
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
        assert!(screen.expand_latest());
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
        assert!(screen.expand_latest());
        assert!(matches!(
            &screen.cemented[3].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("third")
        ));
        assert!(screen.expand_latest());
        assert!(matches!(
            &screen.cemented[4].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("second")
        ));
        assert!(screen.expand_latest());
        assert!(matches!(
            &screen.cemented[5].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("first")
        ));

        // All three expanded: further ctrl+o is a silent no-op.
        assert!(!screen.expand_latest());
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
        assert!(screen.expand_latest());
        assert!(matches!(
            &screen.cemented[4].content,
            LiveContent::ToolExpanded { output, .. }
                if output == &long_tool_output("second")
        ));
        assert!(!screen.expand_latest());
        assert_eq!(screen.cemented.len(), 5);
    }
}
