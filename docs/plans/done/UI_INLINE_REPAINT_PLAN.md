# Plan: Deterministic inline-UI repaint (Approach A)

Handoff plan for refactoring `pluto-cli/src/ui/` so the repaint protocol no
longer relies on cross-frame cursor arithmetic, and so regressions are caught
by property tests instead of manual inspection.

## Context for the implementing agent

Pluto's CLI renders an *inline* TUI (main buffer, no alternate screen) in the
style of Claude Code / Ink: a transcript that scrolls into terminal scrollback
("cement"), plus a pinned live region at the bottom (live content + input box +
status line) that is redrawn every frame.

Current pipeline (all in `pluto-cli/src/ui/`):

```
model.rs   Screen — pure state, event reducers (Screen::on_event, cement_live, ...)
   │
   ▼
view.rs    layout(&Screen, width, term_height, &MadSkin, &Theme) -> Frame
           Frame { cement: Vec<CementRow>, rows, input, status, height,
                   cement_live, caret: Option<Caret { rows_up, col }> }
   │
   ▼
term.rs    repaint(prev: &Frame, next: &Frame, emitted_cement: u64)
               -> (Vec<TermOp>, u64)        // pure diff, no I/O
   │
   ▼
TermSink   StdoutSink (production) / VirtualTerminal (#[cfg(test)])
```

`Renderer` in `mod.rs` glues these together: owns the sink, the previous
`Frame`, and the `emitted_cement` watermark; `draw()` runs `layout` (twice if
`cement_live` triggers), then `repaint`, then executes the ops.

### The two defects being fixed

1. **Rewind depends on the previous frame's caret** (`term.rs` ~lines 74–86):
   `rewind = prev.height - 1 - prev.caret.rows_up`. Three quantities computed
   in two different files on two different frames must agree. Off-by-ones here
   wipe or duplicate transcript lines.
2. **Caret is arithmetic, not structural** (`view.rs` ~lines 76–82):
   `rows_up = status.len() + 1`, `col = 4 + width(input)`. The constants `1`
   and `4` encode the input box's shape (`│ > ` prefix, one bottom border).
   Any change to the box silently breaks them.

Everything else (`wrap_text`, cement watermarking, `VirtualTerminal`) is pure
and already unit-tested — do not rewrite it.

## Goals

- G1: `Frame` carries a flat, region-tagged line list as the single source of
  truth; `caret`, `height`, and the rewind amount are all *derived from that
  one structure*, never from independent arithmetic.
- G2: The repaint protocol's rewind uses only values derivable from `prev`'s
  flat line list (line count + cursor offset), so the two files cannot drift.
- G3: Property tests (`proptest`) prove, over random event sequences:
  (a) cemented scrollback is append-only and never mutated,
  (b) the cursor always lands on the input content line at the correct column,
  (c) the visible tail of the terminal equals the expected live region.
- G4: Golden/snapshot tests per `UiLayout` (Classic/Hybrid/Zen) at several
  widths make rendering changes reviewable as diffs.

## Non-goals

- No ratatui, no alternate screen, no new runtime dependencies.
- No changes to `model.rs` semantics (event reducers stay as-is).
- No changes to markdown rendering (`termimad`), theming, or wrapping logic —
  except where the flat-line refactor forces mechanical touch-ups.
- No visual redesign. Output must remain byte-identical except where a
  pre-existing bug is fixed (any intentional visual change must be called out
  in the PR description).

## Repo conventions to respect

From `AGENTS.md`: production-grade idiomatic Rust; strict encapsulation
(private fields + `new()` constructors; `pub` fields only on plain DTOs);
verify external API signatures against real docs/source before use; do not
commit. Run `cargo test -p pluto-cli` and `cargo clippy -p pluto-cli -- -D warnings`
before declaring done.

The project owner reviews scaffolds first: implement in the steps below and
keep each step compilable and test-green.

## Design

### Step 1 — Flat region-tagged frame (`view.rs`)

Replace `Frame`'s four parallel `Vec`s with one ordered line list:

```rust
/// Which part of the screen a rendered line belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    /// Committed transcript; emitted once into scrollback.
    Cement,
    /// Uncommitted live content (markdown, spinner, tool running, ...).
    Live,
    /// Input box chrome (top/bottom border).
    InputChrome,
    /// The line(s) of the input box that carry the typed text. The caret
    /// belongs to the LAST such line.
    InputContent,
    /// Status line(s) below the input box.
    Status,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub region: Region,
    pub text: String,
    /// Cement sequence id; `Some` iff region == Region::Cement.
    pub cement_id: Option<u64>,
}
```

`Frame` becomes (DTO with `pub` fields is fine per project convention):

```rust
pub struct Frame {
    pub lines: Vec<Line>,          // cement ++ live ++ input ++ status, in order
    pub cement_live: bool,
    pub live_height: usize,        // count of non-Cement lines
    pub caret: Option<Caret>,      // derived, see below
}
```

Derivations (implement as `Frame` constructors/helpers, all pure):

- `live_height = lines.iter().filter(|l| l.region != Region::Cement).count()`
- Caret: find the index `i` of the **last** `InputContent` line. Then
  `rows_up = (live_height - 1) - (number of non-Cement lines before and including i) + 1`
  — i.e. the distance from that line to the last line of the body. `col` =
  display width of the line's prompt prefix (`│ > `) plus
  `UnicodeWidthStr::width(screen.input)` clamped to `width - 1`. The prefix
  width must come from the rendered line itself (find the typed text within
  the line) — not from a hardcoded `4`. A robust way: have
  `render_input_box` return the prefix width alongside the lines, and have
  `layout` pass it into caret derivation. Do not re-parse ANSI; compute prefix
  width before styling is applied.
- Delete `Frame::height()` and the old parallel vectors; update all callers.

`layout()` keeps its signature and its cement/live/status renderers; it just
tags and concatenates instead of filling four vectors. `CementRow` is
subsumed by `Line { region: Cement, cement_id: Some(id), .. }` — remove it.

### Step 2 — Anchored repaint protocol (`term.rs`)

Keep the same op set (`TermOp` unchanged). Rewrite `repaint` so every number
it uses comes from the flat list:

```
rewind:  rows from prev's final cursor position back to the first live line
         = prev.live_height - 1 - prev.caret.rows_up   (same formula, BUT both
           operands now derive from the same structure — Step 1 makes them
           incapable of disagreeing; that is the fix)
emit:    new Cement lines (cement_id > emitted_cement), then all live lines,
         joined with \r\n, final line without trailing newline
caret:   MoveUp(caret.rows_up) if > 0, MoveToColumn(caret.col)
return:  (ops, max cement_id emitted)
```

The op sequence stays: `HideCursor, MoveToColumn(0), MoveUp(rewind)?,
ClearFromCursorDown, Write(body), MoveUp?, MoveToColumn, ShowCursor`.

Do **not** "simplify" further (e.g. moving the cursor back to an anchor at the
end of the frame): the visible cursor must rest at the input caret, so
`rows_up` must round-trip through `prev`. The determinism comes from the
single source of truth plus the invariant tests in Step 3 — that is the
accepted design trade-off; document it in the module doc comment.

Preserve the existing edge behavior:
- first frame: `prev = Frame::default()` (empty, `caret = None`) → rewind 0;
- `caret = None` (defensive) → rewind `live_height - 1`;
- scrolling: when the body write overflows the viewport the terminal scrolls;
  `MoveUp` clamping at row 0 is handled by real terminals and already modeled
  in `VirtualTerminal::exec` (`saturating_sub`). Do not add special cases.

### Step 3 — Property tests (`term.rs` tests + new file)

Add dev-dependencies to `pluto-cli/Cargo.toml`:

```toml
[dev-dependencies]
proptest = "1"
```

Create `pluto-cli/tests/ui_repaint_proptest.rs` (integration test using the
crate's public API — note `VirtualTerminal` is currently `#[cfg(test)]`; you
will need to gate it behind a `#[cfg(any(test, feature = "test-utils"))]`-style
feature or move the proptest into `src/ui/term.rs`'s test module. Prefer
keeping it in-module to avoid a public test feature; decide and note why.)

Strategy:

- Generate random sequences (length 1–40) of `Screen` transitions:
  `push_char` (ASCII + wide chars like `界`), `pop_char`, `submit_input`,
  `on_event(TextChunk | ReasoningChunk | ToolStarted | ToolResult |
  PromptTurnComplete | StreamUsage | Error)`, `tick`, `cycle_layout`, `toggle_mode`.
  Also randomize terminal size per sequence: width 10–120, height 4–40
  (height < live region exercises `cement_live`).
- After each transition, run the real `Renderer::draw` against a
  `VirtualTerminal` and assert:
  1. **Scrollback immutability**: `scrollback_lines()` is prefix-stable — the
     new scrollback equals the old scrollback with zero or more lines appended
     (allowing for lines that scroll off the top *of the screen* into
     scrollback; lines already in scrollback must never change).
  2. **No transcript loss**: every cemented line ever emitted (track the
     expected set from the `Screen`'s cemented items, ANSI-stripped) appears
     in `scrollback ++ screen` exactly once.
  3. **Caret position**: `cursor()` row corresponds to the last `InputContent`
     line in the visible region, and the column equals prefix width +
     `width(screen.input)` clamped — recompute the expectation from the
     `Frame`, not from constants.
  4. **Live region fidelity**: the last `live_height` visible lines (ANSI
     stripped) equal the `Frame`'s live lines.
- Fixed seed / replay: use `proptest`'s default regression-file behavior;
  commit the regression file.

### Step 4 — Golden/snapshot tests (`view.rs` tests)

Add `insta` as a dev-dependency **only if** the owner approves (ask first;
otherwise hand-rolled `expect ==` strings are acceptable). For each
`UiLayout` × widths {20, 40, 80}, snapshot the ANSI-stripped lines of a
canonical screen: one echo, one markdown answer, one completed tool (Ok and
Err), reasoning visible, typed input with a wide char. ANSI-stripped so the
snapshots survive theme tweaks; add one unstripped snapshot per layout to pin
that styling is applied at all.

### Step 5 — Update existing tests and call sites

- `mod.rs` tests reference `visible_lines()` and `cursor()` — should survive
  unchanged; the `cursor_lands_in_the_input_area` test asserts `col == 6`,
  which encodes the old constant — re-derive the expectation from the new
  structural caret.
- `term.rs` tests construct `Frame { cement, height, .. }` literals — port to
  the new `Line`/`Frame` shape.
- `view.rs` tests using `frame.rows` / `frame.input` / `frame.status` — port
  to filtering `frame.lines` by region (add a test helper
  `fn lines_in(frame: &Frame, region: Region) -> Vec<&str>`).
- Check for any other `Frame` consumers: `grep -rn "Frame\b" pluto-cli/src`
  and `grep -rn "CementRow" pluto-cli/src`.

## Task order

1. Step 1 (flat `Frame` + structural caret), port `layout` and `view` tests —
   keep `repaint` working by adapting it minimally to the new `Frame` shape.
2. Step 2 (`repaint` rewrite + doc comment on the protocol invariant).
3. Step 5 (all existing tests green: `cargo test -p pluto-cli`).
4. Step 3 (proptest suite) — expect this to flush out residual edge cases;
   fix in `view.rs`/`term.rs`, not by weakening invariants, unless an
   invariant itself is proven wrong (then document why).
5. Step 4 (snapshots).
6. `cargo clippy -p pluto-cli -- -D warnings`, `cargo fmt`, final full
   `cargo test`.

## Acceptance criteria

- `cargo test -p pluto-cli` green, including the new proptest suite (run with
  default cases; then once with `PROPTEST_CASES=1024`).
- No file outside `pluto-cli/` modified.
- No `pub` fields added to non-DTO structs; `Renderer` fields stay private.
- The rewind/caret derivation contains no integer literals encoding input-box
  geometry (`4`, `+1`) — prefix width and line position come from the line
  list.
- `grep -n "rows_up" pluto-cli/src/ui` shows only the `Caret` struct, its
  derivation in `view.rs`, and its consumption in `term.rs`.

## Pitfalls (read before starting)

- **Wide characters**: caret column and wrap logic use display width
  (`unicode-width`), never `chars().count()` or byte length. The proptest
  alphabet must include wide chars.
- **ANSI in caret math**: styled lines contain escape sequences; any width
  computed from a styled string is wrong. Compute widths pre-styling.
- **`cement_live` double-layout**: `Renderer::draw` re-runs `layout` after
  `screen.cement_live()`; caret/height must be taken from the *second* frame
  everywhere. An earlier bug class was mixing values from the two frames —
  the proptest with tiny terminal heights covers this.
- **Empty input box**: `render_input_box` always emits ≥ 3 lines (top,
  content, bottom) even for empty input; the last `InputContent` line still
  exists. Caret derivation must not `unwrap` on absent content lines — return
  `caret: None` and make `repaint` treat it as "leave cursor at body end".
- **Do not** change `VirtualTerminal`'s model of `MoveUp` clamping or
  scrolling to make a test pass; it mirrors real terminal behavior. If a
  property fails there, the bug is in `repaint`/`layout`.
