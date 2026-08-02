# ui — Rendering Architecture

This document describes how `pluto-cli/src/ui` turns a `Screen` into terminal
output. It is kept next to the code it describes (`view.rs`, `mod.rs`, `term.rs`)
so it can't drift from what's actually rendered. The committed goldens and
region-rank tests are the executable cross-check for the diagrams below.

## The frame: an ordered list of region-tagged lines

`layout()` (view.rs) builds a single `Frame` whose `lines` is an ordered list of
`Line`s, each tagged with a `Region` (view.rs:19-36). The total order is always:

    cement ++ live ++ palette ++ input ++ status

The `┼` line below is the `live_height` boundary (view.rs:162-165): the app owns
and redraws every non-`Cement` line, while `Cement` is handed off.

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
  live tail, so it slots in with no caret arithmetic: `rows_up` (view.rs:188-211)
  is derived purely from line positions.
- **`Region` ordering is pinned by tests**: `golden_region_tags_per_layout_and_width`
  and the `region_rank` ordering assertion in `golden_palette` (view.rs).
- **`Renderer::draw`** (mod.rs) computes the frame, cements overflow
  (`cement_live`), diffs against the previous frame via `repaint`, and writes
  the ops (mod.rs:75-95).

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
produced in `layout()` (view.rs:97-160); the caret `rows_up`/`col` is computed
structurally afterward (view.rs:167, 188-211).
