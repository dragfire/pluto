# Reusable Terminal UI Framework Plan

## Status

Phases 0-6, 8, 9 and 11 are implemented. Phase 7 was superseded by the
component layer (see its section). Phase 10 was implemented and then reverted
(see its section): the screen-mode and capability types were never consumed and
have been removed, so main-buffer natural scrollback is now the crate's
unconditional behavior rather than one selectable policy. Alternate-screen
support remains unbuilt and unplanned. Phase 12 is partial: the profiling work
(items 6-7) is done, the markdown render cache (item 4) is not.

The success criteria at the end of this document are met for the single
transcript screen. A second screen — modal dialogs, confirmation prompts,
selection lists — would need alternate-screen support that no phase here
covers.

## Objective

Evolve `pluto-cli/src/ui` into a reusable retained-mode terminal UI framework
inside Pluto while preserving the current transcript and natural-scrollback
behavior.

The target architecture is:

```text
Terminal events ─┐
Agent events ────┼──► UiReducer ──► UiState
Timers ──────────┘                    │
                                     ▼
                              View / Widget tree
                                     │
                                     ▼
                              Layout + geometry
                                     │
                                     ▼
                              Render primitives
                                     │
                                     ▼
                          Terminal diff / backend
```

The framework should support the current agent transcript UI and future
palettes, confirmations, selection lists, modal dialogs, progress views, and
other Pluto screens. It should remain deliberately smaller than a general
purpose UI framework.

## Design principles

- State transitions are separate from rendering.
- Widgets produce render data; they do not perform terminal I/O.
- Geometry is calculated once and reused for drawing and cursor placement.
- Terminal-specific encoding is isolated behind a backend.
- Application effects, such as submitting a prompt or changing a theme, are
  separate from UI state changes.
- Existing scrollback and repaint invariants remain executable contracts.
- New abstractions are introduced only when they serve multiple real UI
  components.

## Phase 0: Establish a clean baseline

Before architectural work:

1. Preserve or checkpoint the current dirty worktree.
2. Resolve the current formatting failure.
3. Remove or quarantine the intentionally panicking `repro_debug` test.
4. Resolve the raw terminal-operation snapshot mismatch.
5. Add the minimized cursor regression as a named test:

   ```text
   two spaces
   width = 10
   height = 10
   Transcript layout
   ```

6. Make the complete UI gate green:

   ```text
   cargo test -p pluto-cli
   PROPTEST_CASES=1024 cargo test -p pluto-cli
   cargo clippy -p pluto-cli --all-targets -- -D warnings
   cargo fmt --check
   ```

### Exit criteria

- No debug-only panic test runs in the normal suite.
- The cursor invariant passes for the minimized regression.
- Existing goldens and differential tests pass.
- Repaint behavior is stable before framework migration begins.

## Phase 1: Define framework contracts

Create stable contracts before moving implementation details.

Suggested module organization:

```text
pluto-cli/src/ui/
├── mod.rs
├── state.rs
├── event.rs
├── reducer.rs
├── command.rs
├── geometry.rs
├── render.rs
├── widget.rs
├── backend/
│   ├── mod.rs
│   ├── crossterm.rs
│   └── test.rs
└── views/
    ├── transcript.rs
    ├── input.rs
    ├── palette.rs
    └── status.rs
```

The existing modules may remain temporarily while responsibilities are
extracted incrementally.

### UI event contract

Introduce a UI-owned event type instead of exposing `AgentEvent` directly to
the model:

```rust
pub enum UiEvent {
    Key(KeyEvent),
    Paste(String),
    Resize { width: u16, height: u16 },
    Tick,
    Agent(AgentEvent),
    Command(UiCommand),
}
```

This keeps terminal and engine event types at the controller boundary.

### Intent and effect contract

Separate user intent from external side effects:

```rust
pub enum UiIntent {
    InsertChar(char),
    DeleteBackward,
    Submit,
    Cancel,
    PaletteUp,
    PaletteDown,
    ExecuteCommand,
    ToggleMode,
    ToggleLayout,
}

pub enum UiEffect {
    SubmitPrompt(String),
    CancelAgent,
    SetTheme(ThemeName),
    PersistPreferences,
    Quit,
}
```

The reducer updates UI state. The controller executes effects.

### Reducer contract

Start with a concrete `UiState::update` method. Generalize into a public trait
only after a second real screen needs it:

```rust
pub trait Reducer {
    type Event;
    type Effect;

    fn reduce(&mut self, event: Self::Event) -> Vec<Self::Effect>;
}
```

## Phase 2: Encapsulate and normalize UI state

Refactor `Screen` into a state object with private fields.

Suggested shape:

```rust
pub struct UiState {
    transcript: Vec<TranscriptItem>,
    active_turn: Option<ActiveTurn>,
    input: InputState,
    palette: PaletteState,
    preferences: UiPreferences,
    usage: UsageState,
    viewport: Viewport,
}
```

### Separate domain concepts

Replace the overloaded `LiveContent` enum with focused types:

```rust
pub enum TranscriptItem {
    UserMessage(UserMessage),
    AssistantMessage(AssistantMessage),
    Reasoning(ReasoningBlock),
    Tool(ToolRecord),
    Error(ErrorRecord),
}

pub enum ActiveTurn {
    Thinking,
    AssistantText(String),
    Reasoning(String),
    RunningTool(RunningTool),
    Error(String),
}
```

`ToolExpanded` should not be a transcript-content variant. Expansion is a view
state or interaction state:

```rust
pub struct ToolViewState {
    expanded: HashSet<ToolId>,
}
```

This avoids representing a visual expansion request as a new conversation
item.

### Encapsulation rules

- Make `UiState` fields private.
- Use constructors for valid initial state.
- Expose read-only queries for rendering.
- Expose intent methods for mutations.
- Keep DTOs public only when they cross module boundaries.
- Prevent direct mutation of input, palette, busy state, and transcript IDs.

### State invariants

Document and test that:

- palette selection is valid for the current candidate set;
- transcript IDs are monotonic;
- active-turn state and busy state agree;
- tool results correspond to active tool IDs;
- input geometry is derived from one source of truth;
- preferences cannot bypass validation.

## Phase 3: Extract command handling

Move all slash-command parsing out of `main.rs`.

The palette, parser, execution logic, and command registry should consume the
same definitions.

A simple initial representation is:

```rust
pub struct CommandSpec {
    pub name: &'static str,
    pub summary: &'static str,
    pub effect: CommandEffect,
}
```

Commands should produce one of:

```rust
pub enum CommandEffect {
    Ui(UiAction),
    Application(AppEffect),
}
```

Examples:

```text
/layout zen        → Ui(SetLayout(Zen))
/theme dark        → Application(SetTheme(Dark))
/expand 2          → Ui(ExpandTool(2))
/quit              → Application(Quit)
```

### Exit criteria

- No command parsing remains in `main.rs`.
- Palette selection and direct command execution use identical resolution.
- Unknown slash commands retain current prompt behavior.
- Tests cover parsing, selection precedence, and recognized no-op commands.

## Phase 4: Extract terminal backend semantics

The existing `TermOp` layer is a useful foundation. Generalize it without
making the UI depend on Crossterm.

Suggested boundary:

```rust
pub trait TerminalBackend {
    type Error;

    fn size(&self) -> Result<Size, Self::Error>;
    fn apply(&mut self, command: TerminalCommand) -> Result<(), Self::Error>;
    fn flush(&mut self) -> Result<(), Self::Error>;
}
```

Framework-owned terminal commands might include:

```rust
pub enum TerminalCommand {
    HideCursor,
    ShowCursor,
    MoveCursor(Position),
    Clear(ClearMode),
    Write(RenderText),
    ScrollRegion(ScrollRegion),
}
```

The Crossterm implementation translates these commands into ANSI/Crossterm
operations. The virtual terminal and `vt100` parser remain independent test
backends.

Do not let the backend receive arbitrary already-styled strings as its main
semantic input. The renderer should produce structured text, and the backend
should encode it.

## Phase 5: Introduce structured render primitives

Replace ANSI-encoded line strings with structured render data:

```rust
pub struct RenderLine {
    pub region: Region,
    pub spans: Vec<Span>,
}

pub struct Span {
    pub text: String,
    pub style: Style,
}
```

Possible style representation:

```rust
pub struct Style {
    pub foreground: Option<Color>,
    pub background: Option<Color>,
    pub attributes: Attributes,
}
```

### Benefits

- Display width is calculated before ANSI encoding.
- Repaint compares semantic content.
- Styling changes do not affect geometry.
- Alternate terminal backends become possible.
- Tests inspect text and style independently.
- ANSI stripping helpers become unnecessary in most tests.

The resulting frame should look conceptually like:

```rust
pub struct RenderFrame {
    pub lines: Vec<RenderLine>,
    pub cursor: Option<CursorTarget>,
    pub scrollback: ScrollbackPlan,
}
```

The cursor should be represented by a semantic anchor rather than only a
`rows_up` value:

```rust
pub struct CursorTarget {
    pub line: LineId,
    pub column: u16,
}
```

The frame compiler resolves that anchor into terminal coordinates.

## Phase 6: Centralize geometry and layout

Introduce explicit geometry types:

```rust
pub struct Size {
    pub width: u16,
    pub height: u16,
}

pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}
```

Use a two-step layout process:

```text
Widget tree
   │
   ▼
measure(constraints) → desired size
   │
   ▼
layout(rect) → positioned render nodes
```

The current screen can initially remain a vertical layout:

```text
Root
├── Transcript
├── ActiveTurn
├── Palette
├── Input
└── Status
```

### Input geometry

Create one authoritative layout result:

```rust
pub struct InputLayout {
    pub lines: Vec<RenderLine>,
    pub caret: Caret,
}
```

The same result must determine:

- rendered rows;
- wrapped input content;
- caret row;
- caret column;
- overflow behavior.

This is the highest-value geometry refactor because it directly addresses the
current cursor mismatch.

### Wrapping rules

Add dedicated tests for:

- widths zero and one;
- double-width characters;
- combining characters;
- trailing spaces;
- hard newlines;
- long unbroken tokens;
- style-independent width;
- caret at the right edge;
- input wrapping at terminal boundaries.

## Phase 7: Add a small widget system — superseded

**Status: superseded by the component layer.** Phases 8–9 were implemented
directly against `ui::components` (`View` renders into a `ViewContext`,
`Behavior` returns effects from a pure transition), which covers what this
phase was reaching for without a second, competing widget tree. The
speculative `ui::widget` module has been deleted; the sketch below is kept for
historical context only.

Begin with a small compositional widget model rather than a large trait
hierarchy.

Initial primitives:

```text
Widget
├── Text
├── StyledText
├── Spacer
├── Paragraph
├── Input
├── List
├── Column
├── Row
├── Border
└── Overlay
```

A possible trait is:

```rust
pub trait Widget {
    fn measure(&self, constraints: Constraints) -> Size;
    fn render(&self, area: Rect, ctx: &mut RenderContext);
}
```

Widgets should emit render nodes only. Cursor placement, scrollback, diffing,
and terminal I/O remain renderer/backend responsibilities.

Stateful controls can expose intents:

```rust
pub trait Component {
    fn handle(&mut self, event: &UiEvent) -> ComponentResult;
    fn render(&self, area: Rect, ctx: &mut RenderContext);
}
```

Use this initially for the input editor, palette, lists, and modal
confirmations. Static transcript rendering can remain a regular view function.

### The intent stream, considered and dropped

An earlier draft put a `UiIntent` enum between `UiEvent` and model mutations:
the reducer would translate keys into semantic units (`Submit`, `PaletteUp`,
`CompleteSelected`, …) and act on those. It was declared in `contract.rs`, no
producer was ever written, and it has now been deleted.

The reason it never landed: intents want to be component-independent, but the
drafted variants were not — a third of them named the widget they belonged to
(`PaletteUp`, `PaletteDismiss`, `CompleteSelected`). Adding history navigation
would have produced `HistoryUp` beside `PaletteUp`, both meaning "up arrow, in
a particular mode". That is a keymap with extra indirection, not a semantic
layer. Per-component key handling — `state.rs` for global chords, each
`Behavior` impl for its own keys — keeps mode-dependent meaning (`Tab`
completes in the palette, not elsewhere) local and free.

Revisit only if configurable keybindings land, and note that the natural shape
for those is a `(mode, key) -> action` keymap resolved *before* dispatch, with
components keeping their behavior — not a flat global intent enum.

## Phase 8: Migrate the current UI into components

Migrate in this order.

### 8.1 Input component

Owns:

- text buffer;
- caret position;
- wrapping;
- input chrome;
- paste/delete/insert behavior.

Does not own:

- agent submission;
- slash-command execution;
- theme persistence.

### 8.2 Palette component

Owns:

- filtered candidates;
- selected index;
- navigation;
- palette rendering.

Receives the command registry through a read-only reference.

### 8.3 Transcript component

Owns rendering of:

- transcript items;
- tool summaries and bodies;
- expansion display state;
- markdown content.

The transcript model remains in `UiState`.

### 8.4 Status component

Consumes a read-only DTO:

```rust
pub struct StatusModel {
    pub mode: Mode,
    pub layout: UiLayout,
    pub usage: UsageState,
}
```

### 8.5 Root screen

Composes the components:

```text
RootScreen
├── TranscriptView
├── ActiveTurnView
├── PaletteView
├── InputComponent
└── StatusView
```

## Phase 9: Replace `Renderer::draw` with a frame pipeline

Current conceptual flow:

```text
Screen
  → layout
  → maybe mutate Screen
  → layout again
  → repaint
  → terminal ops
```

Target flow:

```text
UiState
  → FrameCompiler
  → RenderFrame
  → FrameDiff
  → TerminalCommand stream
  → Backend
```

The controller applies state normalization before rendering. The frame
compiler itself should not mutate state.

### Scrollback handling

Preserve the current natural-scrollback behavior but formalize it:

```rust
pub struct ScrollbackPlan {
    pub append: Vec<RenderLine>,
    pub live_tail: Vec<RenderLine>,
}
```

The frame diff owns the emitted watermark. The model does not know whether a
backend uses natural scrollback, an alternate screen, or an in-memory
viewport.

## Phase 10: Make backend modes explicit

> **Superseded.** `ScreenMode`, `TerminalCapabilities`, and
> `FramePresentation::Fullscreen` were implemented as described below, then
> removed: nothing ever constructed them, and the compositor branches reading
> `Fullscreen` were unreachable. Making the policy explicit in types without a
> consumer bought nothing and cost two dead branches in the render path. The
> current behavior — main buffer, natural scrollback, unconditionally — is
> documented in `pluto-tui/ARCHITECTURE.md`. Alternate-screen support remains
> unbuilt; design it against a real consumer rather than restoring these types.

The current design assumes main-buffer rendering with natural scrollback. Make
that a backend policy:

```rust
pub enum ScreenMode {
    MainBufferScrollback,
    AlternateScreen,
}
```

Backend capabilities can be represented as:

```rust
pub struct TerminalCapabilities {
    pub true_color: bool,
    pub unicode: bool,
    pub alternate_screen: bool,
    pub mouse: bool,
}
```

Do not implement alternate-screen support immediately. First make the current
behavior explicit so it is not accidentally embedded in generic rendering
code.

## Phase 11: Testing strategy

Divide tests by architectural layer while keeping the existing differential
tests active.

### Model and reducer tests

Test:

- event transitions;
- command effects;
- busy-state invariants;
- tool lifecycle;
- palette selection;
- expansion state;
- cancellation and error behavior;
- reducer determinism.

### Geometry tests

Test:

- exact line widths;
- cursor positions;
- wrapping;
- wide and combining characters;
- tiny terminals;
- overflow behavior.

### Render tests

Test structured output without ANSI:

- region ordering;
- style assignment;
- layout policy;
- transcript and tool rendering;
- palette selection state.

### Backend tests

Test:

- semantic command encoding;
- cursor movement;
- clearing;
- scrolling;
- ANSI output.

### Differential tests

Continue feeding the same command stream into:

```text
VirtualTerminal
vt100
```

Compare:

- visible cells;
- cursor position;
- scrollback;
- cursor visibility;
- styles where practical.

### Property tests

Retain and extend these invariants:

- scrollback is append-only;
- redraw is idempotent;
- rendered lines obey width bounds;
- cursor anchors resolve correctly;
- transcript lines are never lost;
- cement watermarks are monotonic;
- rendering does not mutate state;
- reducer application is deterministic.

## Phase 12: Performance and ergonomics

Only after correctness is stable:

1. Avoid cloning entire frames where possible.
2. Reuse buffers in the frame compiler.
3. Diff structured lines before ANSI encoding.
4. Cache markdown rendering when content and width are unchanged.
5. Avoid allocating strings for unchanged terminal operations.
6. Measure redraw latency using the existing profiler.
7. Compare full redraw and surgical repaint behavior.

Do not optimize `TermOp` allocation until the structured render model is
stable.

## Proposed implementation order

```text
1. Clean current test and format baseline
2. Add named cursor regression
3. Encapsulate Screen state
4. Introduce UiEvent / UiIntent / UiEffect
5. Centralize command handling
6. Extract terminal backend contract
7. Introduce structured styled render lines
8. Centralize input geometry
9. Add geometry primitives
10. Extract Input and Palette components
11. Extract Transcript and Status views
12. Introduce root widget composition
13. Replace Renderer::draw with the frame compiler pipeline
14. Add backend policy and capabilities
15. Run the performance pass and document extension points
```

## Risks and mitigations

| Risk | Mitigation |
| --- | --- |
| Repaint regressions during migration | Keep virtual-terminal and `vt100` differential tests active |
| Framework abstractions become excessive | Introduce abstractions only when required by a second real component |
| State becomes split across widgets and model | Keep the reducer as the sole owner of application state |
| ANSI styling corrupts geometry | Represent styled spans before terminal encoding |
| Scrollback behavior changes accidentally | Preserve `ScrollbackPlan` invariants and transcript goldens |
| Commands become coupled to `main.rs` | Use a central command registry and effect boundary |
| Input behavior regresses | Migrate input first and give it dedicated geometry tests |

## Architectural success criteria

The framework is ready for additional Pluto screens when:

- a new screen can reuse the terminal backend, geometry types, render
  primitives, and diff engine;
- a stateful widget can be tested without a real terminal;
- rendering a frame has no side effects on `UiState`;
- terminal encoding is replaceable;
- input, palette, list, and transcript components share composition and layout
  mechanisms;
- the existing UI test gate remains green;
- adding a new command does not require editing `main.rs` parsing logic.

The core long-term abstraction should remain four concepts:

```text
UiState
Reducer
Widget/View tree
Terminal backend
```

Everything else should remain replaceable implementation detail.
