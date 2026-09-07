# ui — Rendering Architecture

This document describes how `pluto-cli/src/ui` turns a `Screen` into terminal
output and how input reaches that model. The relevant layers are the reducer
and contracts (`state.rs`, `contract.rs`, `command/`), component views and
behaviors (`components/`), layout composition (`view/layout.rs`), and the
structured frame/driver path.

**Where the files live.** The rendering primitives were extracted into the
`pluto-tui` crate. Unqualified `render.rs`, `frame.rs`, `driver.rs`,
`backend.rs`, `term.rs`, `theme.rs`, and `markdown.rs` below mean
`pluto-tui/src/…`, not `pluto-cli/src/ui/…`. What remains in this directory is
the Pluto-specific half: `Screen` and its reducer, the command registry, the
region views in `components/`, `view/layout.rs`, and the app-level `frame.rs`
(`ScreenCompile`) and `contract.rs` (`UiEvent`/`UiEffect`) that adapt the
framework's contracts to Pluto's types. Inline `file.rs:NN` line citations
predate that move and are not currently verified.

For the framework side of that boundary — the render pipeline, scrollback
planning, repaint strategy selection, and terminal geometry — see
`pluto-tui/ARCHITECTURE.md`. This document covers the Pluto-specific half.

The committed goldens and UI invariants are the executable cross-check for the
diagrams below.

## The frame: an ordered list of region-tagged render lines

`layout()` (view.rs:59) builds a single `Frame` whose `lines` is an ordered list
of `RenderLine`s, each tagged with a `Region`. The total order is always:

    cement ++ live ++ palette ++ input ++ status

`Region` is defined once in `render.rs:94` and re-exported as `view::Region`; the
old per-file duplicate is gone. The `┼` line below is the `live_height` boundary
(view.rs:89): the app owns and redraws every non-`Cement` line, while `Cement`
is handed off.

```
           ┌────────────────────────────────────────────────┐
           │              F R A M E  (this redraw)          │
           │                                                │
  ▲        │  ┌──────────────────────────────────────────┐  │
  │        │  │ Region::Cement        "scrollback tail"  │  │  ─── appended once
  │ CEMENT │  │  · user echo           ══════════════    │  │      to the terminal's
  │        │  │  · assistant markdown  actually IN the   │  │      natural scrollback
  │history │  │  · tool outputs        terminal buf      │  │      (main-buffer mode)
  │        │  └──────────────────────────────────────────┘  │
  │        │                                                │
  ▼        │  Region::Live         (spinner, running tool)  │
  │ LIVE   │  Region::Palette      (slash-command dropdown) │  ◀── live_height
  │        │  Region::InputChrome  (spacer / box rim)       │      = non-Cement count,
  │redrawn │  Region::InputContent ("❯ /theme d▊")          │      the tail redrawn
  │ every  │  Region::InputChrome  (box bottom)             │      every frame
  │ frame  │  Region::Status       ("[build]  transcript")   │
  ▼        │                                                │
           └────────────────────────────────────────────────┘
                  caret rows_up derived from line positions
```

- **`Cement`** — submitted/dispatched history. In main-buffer mode these lines
  are pushed into the terminal's own scrollback buffer (real, user-scrollable
  history). They remain in the model and frame, but the emission watermark
  ensures the terminal receives each cement line only once.
- **The live tail** — every non-`Cement` line: `Live`, `Palette`,
  `InputChrome`, `InputContent`, `Status`. Its height is `live_height`, and the
  driver redraws it as a full frame every emission.
- **`Region::Palette`** only contributes rows when the palette is open (input
  starts with `/`); otherwise `PaletteView` emits no rows. It is part of the
  live tail, so it slots in with no caret arithmetic: `rows_up` is derived
  structurally from the line positions.
- **`Region` ordering is pinned by tests**: `golden_region_tags_per_layout_and_width`
  and the `region_rank` ordering assertion in `golden_palette` (view.rs).

## Structured lines: `RenderLine` and `Span`

Since the line-type unification, layout no longer produces pre-styled ANSI
strings. Each `RenderLine` (render.rs:107) is:

```rust
pub struct RenderLine {
    pub region: Region,
    pub spans: Vec<Span>,
    pub cement_id: Option<u64>,   // Some iff region == Cement
    pub attributes: Attributes,    // line-level reverse/bold/dim
}
```

`Span` (render.rs:48) is one of:

- `Plain(String)` — unstyled text, written verbatim.
- `Styled { text, style }` — text plus an explicit `Style` (`foreground`,
  `background`, `attributes`).
- `RawAnsi(String)` — an opaque already-styled fragment, passed through
  verbatim. Its display width is computed from the *visible* text, never the
  escape bytes. Assistant markdown no longer arrives this way: it is rendered
  by `markdown.rs`, which walks a `pulldown-cmark` pull parser into rows of
  `Span`s carrying a semantic `Style`. `RawAnsi` survives for other
  pre-styled fragments; see `markdown.rs`'s header comment for why
  markdown moved off of it.

Components (in `components/`) emit spans through a `ViewContext` line
accumulator: `push` takes spans, `push_plain` takes a plain string, and
`push_line` takes a fully-constructed `RenderLine` (e.g. a palette row carrying
a line-level `reverse` attribute). A component implements `RegionView`, whose
`render(&self, ctx: &mut ViewContext)` sees the read-only `ViewEnv { screen,
registry }` and mutates only the context — never UI state. Its defaulted `Out`
parameter lets a view hand facts back to the compositor rather than writing to a
shared side channel; `TranscriptView` uses it to report `TranscriptHints`.

`view/layout.rs` composes the eight region views — transcript, approval,
palette, model picker, agent picker, input, status, exit confirmation — into the
flat `RenderLine` list, then derives `live_height` and the caret. Which of them
run depends on the frame: a fullscreen overlay short-circuits to the picker plus
exit confirmation, and a pending approval owns the live tail and suppresses the
composer.

Component behavior is separate from rendering. `UiState::reduce` is the single
dispatcher for `UiEvent`s and delegates transient key handling to behavior
objects such as `InputBehavior` and `PaletteBehavior`. Behaviors mutate the
owner state that `Screen` composes; a named `Screen` transition remains only
when one interaction must update several owners, and each behavior returns
`UiEffect`s for `main.rs` to execute against the runner, database, preferences,
theme, or process lifetime. `Composer` owns the input/palette invariant and
receives the current command registry plus turn facts at each edit, while
`StatuslineState`, `Selection`, `ModalStack`, `TurnState`, `TokenMeter`,
`ModelRefresh`, and `Transcript` keep their own fields private. This keeps
views on borrowed reads and prevents component extraction from splitting
invariants across state owners. `InputBehavior` maps Up/Down to
session-scoped prompt recall through `Composer`, guarded by
`palette_visible` so an open palette keeps steering its own selection.

## Encoding: from spans to terminal bytes

Rendering never needs an ANSI stripper: display width is computed from visible
span text (`Span::display_width`), and helper `strip_ansi` (render.rs:177)
exists only for raw fragments and terminal-string tests. Terminal bytes are
produced by `encode_line(&RenderLine)` (render.rs:290) / `encode_span(&Span)`
(render.rs:250): `Styled` emits crossterm-compatible SGR + text + reset, `Plain`
and `RawAnsi` pass through verbatim, and line-level `attributes` wrap the whole
line (used for the reversed-video selected palette row). The encoder matches
crossterm 0.29's byte order exactly, so the committed `styled-*.snap` goldens
pin the exact SGR bytes.

## The rendering pipeline

`view::layout` is the single source of truth; the `FrameCompiler` consumes the
same structured `RenderLine` list, so layout and emission cannot drift.

```
                    ┌──────────────────────────────────────────┐
                    │  view::layout ─► Frame (Vec<RenderLine>) │   shared layout
                    └───────────────────┬──────────────────────┘
                                        ▼
                              FrameCompiler::compile
                              ─► plan_scrollback (append-once vs live tail)
                              ─► FrameDriver
                              ─► Backend::write  (CrosstermBackend<Stdout>,
                                                    or VirtualTerminal under test)
```

- **Pipeline** — `FrameCompiler` compiles the layout into a `RenderFrame`,
  `plan_scrollback` splits it into append-once scrollback vs. the redrawn live
  tail against a monotonic `EmissionState` watermark, and `FrameDriver`
  (driver.rs:40) renders onto any `Backend` (backend.rs:83) as a full redraw
  (rewind to the live top → clear down → emit append++live_tail → park the
  caret).

Normal runtime rendering uses `CrosstermBackend<Stdout>` with this pipeline;
tests and tooling drive the same driver over the `VirtualTerminal` model. An
in-memory `VirtualTerminal` also serves as an independent terminal emulator for
assertions and a `vt100` oracle checks the `Backend` adapter's output. `Cement`
rows are appended into the terminal's natural scrollback exactly once; on a
settled resize the driver purges and rebuilds from the in-memory transcript,
replaying a capped canonical suffix.


## Annotated example (transcript layout, dark theme)

```
        TERMINAL BUFFER (main-buffer mode)                   REGION   IS "LIVE"?
  ┌────────────────────────────────────────────────┐
  │                                                │
  │   you: "write a rust fn to add two ints"       │
  │   ───────────────────────────                  │
  │   assistant: Hello! Here's the function:       │
  │     fn add(a: i32, b: i32) -> i32 {            │
  │       a + b                                    │  ── Region::Cement     NO
  │     }                                          │      (appended to
  │   ───────────────────────────                  │       terminal scrollback,
  │                                                │       never re-rendered)
  │   ▸ ran: rustc (tool output preview)           │
  │      ~44 more lines…  [/expand]                │
  │                                                │
  ┼────────────────────────────────────────────────┼  ◀── live_height
  │                                                │
  │   assistant: Running the code… ⌛              │  ── Region::Live        YES
  │                                                │
  │   ▸ theme dark    switch to the dark theme     │  ── Region::Palette     YES
  │     theme light   switch to the light theme    │      (only when open)
  │                                                │
  │   ╭──────────────────────────────────────────╮ │
  │   │ ❯ /theme d▊                              │ │  ── Region::InputChrome YES
  │   ╰──────────────────────────────────────────╯ │      Region::InputContent
  │   [build]  transcript  ctx 0/200k  in 0  out 0│  ── Region::Status       YES
  └────────────────────────────────────────────────┘
```

- **Above `┼`** (`Cement`): the conversation so far — user echoes, completed
  assistant turns, completed tool outputs. In main-buffer mode these live in the
  terminal's scrollback.
- **Below `┼`** (the live tail): the running turn (spinner/`Live`), the open
  palette (`Palette`), the input box (`InputChrome`/`InputContent`), and the
  status bar (`Status`). This slice is redrawn in full on every frame.

The echo → turn-spacer → assistant/tool cement ordering, spinner, and chrome are
produced by the component views through `layout()`; the caret `rows_up`/`col` is
computed structurally afterward.
