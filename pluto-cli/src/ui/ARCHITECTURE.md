# ui — Rendering Architecture

This document describes how `pluto-cli/src/ui` turns a `Screen` into terminal
output. It is kept next to the code it describes (`view.rs`, `render.rs`,
`term.rs`, `frame.rs`, `shadow.rs`, `mod.rs`) so it can't drift from what's
actually rendered. The committed goldens (`ui/snapshots/`) and the region-rank
tests are the executable cross-check for the diagrams below.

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
  │redrawn │  Region::InputContent ("› /theme d▊")          │      the tail redrawn
  │ every  │  Region::InputChrome  (box bottom)             │      every frame
  │ frame  │  Region::Status       ("[build] transcript")   │
  ▼        │                                                │
           └────────────────────────────────────────────────┘
                  caret rows_up derived from line positions
```

- **`Cement`** — submitted/dispatched history. In main-buffer mode these lines
  are pushed into the terminal's own scrollback buffer (real, user-scrollable
  history). The app wrote them once and never re-renders them.
- **The live tail** — every non-`Cement` line: `Live`, `Palette`,
  `InputChrome`, `InputContent`, `Status`. This whole slice is obliterated and
  redrawn each frame; its height is `live_height`.
- **`Region::Palette`** only contributes rows when the palette is open (input
  starts with `/`); otherwise `render_palette` yields `[]`. It is part of the
  live tail, so it slots in with no caret arithmetic: `rows_up` (view.rs:142)
  is derived purely from line positions.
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
- `RawAnsi(String)` — an opaque already-styled fragment (markdown rendered by
  `termimad`), passed through verbatim. Its display width is computed from the
  *visible* text, never the escape bytes. This is a documented limitation:
  the model is structurally unified, but markdown styling isn't yet decomposed
  into `Style`/`Span`.

Components (in `components/`) emit spans through a `ViewContext` line
accumulator (components/mod.rs:30): `push` takes spans, `push_plain` takes a
plain string, and `push_line` takes a fully-constructed `RenderLine` (e.g. a
palette row carrying a line-level `reverse` attribute). `view::layout`
(view.rs:59) composes the four region views (transcript, palette, input,
status) into the flat `RenderLine` list, then derives `live_height` and the
caret.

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

## Two pipelines, one layout

`view::layout` is the single source of truth; **both** renderers consume the
same structured `RenderLine` list, so they cannot drift on layout.

```
                    ┌──────────────────────────────────────────┐
                    │  view::layout ─► Frame (Vec<RenderLine>) │   single source
                    └───────────────────┬──────────────────────┘
                                        │
            ┌───────────────────────────┴──────────────────────────┐
            ▼                                                     ▼
 legacy   term::repaint (term.rs:135)                    new   FrameCompiler::compile
            prev/next diff → TermOp stream                (frame.rs:65) ─► framing
            Renderer::draw (mod.rs)                       plan_scrollback (frame.rs:86)
            writes line.text via encode_line              ─► NewDriver (shadow.rs:40)
            ─► TermSink (stdout / VirtualTerminal)        writes via Backend::write
                                                           ─► VirtualTerminal / Crossterm
```

- **Legacy pipeline** — `Renderer` (mod.rs:27) normalizes the model through
  `view::normalize` (view.rs:123), then `repaint` (term.rs:135) diffs `prev`
  against `next` and emits a `TermOp` stream: new `Cement` rows once into
  scrollback, and the live tail redrawn every frame (surgical in-place path for
  typing at term.rs:204, full clear+rewrite otherwise at term.rs:275).
- **New pipeline** — `FrameCompiler` (frame.rs:40) compiles the same layout,
  `plan_scrollback` (frame.rs:86) splits it into append-once scrollback vs. the
  redrawn live tail against a monotonic `EmissionState` watermark, and
  `NewDriver` (shadow.rs:40) renders onto any `Backend` (backend.rs:83). It only
  does a full redraw — functionally simpler than the surgical diff.

The `dual` harness drives a screen sequence through both terminals and asserts
final-state equivalence after every event; runtime shadow mode
(`ShadowController`, shadow.rs) logs divergence without touching stdout.

Because both pipelines now emit the same structured lines (and therefore the
same bytes), there is no longer a diverging ANSI-strip step in the new pipeline
— the old `compile_line` adapter was deleted.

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
  │   │ › /theme d▊                              │ │  ── Region::InputChrome YES
  │   ╰──────────────────────────────────────────╯ │      Region::InputContent
  │   [build] transcript  ctx 0/200000  in 0  out 0│  ── Region::Status       YES
  └────────────────────────────────────────────────┘
```

- **Above `┼`** (`Cement`): the conversation so far — user echoes, completed
  assistant turns, completed tool outputs. In main-buffer mode these live in the
  terminal's scrollback.
- **Below `┼`** (the live tail): the running turn (spinner/`Live`), the open
  palette (`Palette`), the input box (`InputChrome`/`InputContent`), and the
  status bar (`Status`). This slice is redrawn in full on every frame.

The echo → turn-spacer → assistant/tool cement ordering, spinner, and chrome are
produced in `layout()` (view.rs:59); the caret `rows_up`/`col` is computed
structurally afterward (`derive_caret`, view.rs:142).
