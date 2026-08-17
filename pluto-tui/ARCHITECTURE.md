# pluto-tui — Framework Architecture

`pluto-tui` is the terminal framework Pluto's UI is built on. It owns
everything between "an application has some state" and "bytes reach the
terminal": layout accumulation, span styling, scrollback planning, repaint
strategy, and the terminal boundary itself.

Its defining constraint is **application independence**. The crate names no
Pluto type — no `Screen`, no `CommandRegistry`, no render-policy field. The
boundary is enforced mechanically by a check in `AGENTS.md`:

```
rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src
```

must produce no matches. `examples/todo.rs` is the executable proof: a complete
application built on the framework that shares nothing with Pluto, and its test
is part of the required gate. If a change to this crate can only be exercised
from `pluto-cli`, the abstraction has leaked.

The second defining idea is that this is an **inline, main-buffer** framework.
Pluto is not a fullscreen TUI that owns the alternate screen; it prints into
your shell session and its transcript becomes real terminal scrollback you can
select and scroll with native keys. Almost every non-obvious decision below
follows from that.

---

## The pipeline

```text
  Application state (Screen, TodoState, …)
        │
        │  ① views append lines
        ▼
  ┌──────────────────────────────────────────────────────────┐
  │ ViewContext         view.rs                              │
  │   env: E  ·  theme  ·  width  ·  lines: Vec<RenderLine>  │
  │   caret_column                                           │
  └──────────────────────────────────────────────────────────┘
        │  ② FrameBuilder::finish  → derives live_height + caret
        ▼
  ┌──────────────────────────────────────────────────────────┐
  │ Frame               frame.rs        (application layout) │
  │   lines · cement_live · live_height · caret               │
  └──────────────────────────────────────────────────────────┘
        │  ③ FrameCompiler::compile_layout(frame, size)
        ▼
  ┌──────────────────────────────────────────────────────────┐
  │ RenderFrame         render.rs       (pure, no state)     │
  │   lines · cursor: CursorTarget · viewport                │
  └──────────────────────────────────────────────────────────┘
        │  ④ plan_scrollback(frame, &mut EmissionState)
        ▼
  ┌──────────────────────────────────────────────────────────┐
  │ ScrollbackPlan                                           │
  │   append   → emitted ONCE into native scrollback         │
  │   live_tail→ redrawn every frame                         │
  └──────────────────────────────────────────────────────────┘
        │  ⑤ FrameDriver picks a repaint strategy
        ▼
  ┌──────────────────────────────────────────────────────────┐
  │ Backend       command(TerminalCommand) · write(RenderLine)│
  └──────────────────────────────────────────────────────────┘
        │
   ┌────┴─────────────────────┐
   ▼                          ▼
 CrosstermBackend        VirtualTerminal
 (real terminal)         (in-memory model, tests)
```

Stages ①–④ are pure. All mutable state in the render path lives in exactly two
places: the `EmissionState` watermark and the `InlineViewport` geometry, both
owned by `FrameDriver`.

---

## Module map

| Module | Responsibility |
|---|---|
| `contract.rs` | `UiEvent<A>`, `Key`, `Reducer` — the input boundary |
| `view.rs` | `ViewContext`, `View`, `Behavior`, `FrameBuilder`, `derive_caret` |
| `render.rs` | `Span`, `Style`, `RenderLine`, `Region`, `RenderFrame`, SGR encoding |
| `frame.rs` | `Frame`, `FrameCompiler`, `EmissionState`, `plan_scrollback` |
| `driver.rs` | `FrameDriver` — repaint strategy selection and emission |
| `backend.rs` | `Backend` trait, `TerminalCommand`, `CrosstermBackend` |
| `term.rs` | `VirtualTerminal` — in-memory terminal emulator for tests |
| `geometry.rs` | `Size`, `Rect`, `Position`, `InlineViewport`, width helpers |
| `text.rs` | Span-aware wrapping and styling helpers |
| `theme.rs` | `Theme`, `ThemeCatalog`, bundled palettes |
| `markdown.rs` | Markdown → styled `Row`s (feature `markdown`, **default-off**) |

---

## The data model

### Spans carry semantics, not bytes

```rust
pub enum Span {
    Plain(String),                          // written verbatim
    Styled { text: String, style: Style },  // encoder generates the SGR
    RawAnsi(String),                        // opaque pre-styled bytes
}
```

The rule that makes this work: **display width is always computed from visible
text, before any ANSI encoding.** `Span::display_width` measures `Plain` and
`Styled` directly with `unicode-width`, and for `RawAnsi` it strips escapes
first. Styling therefore can never corrupt geometry, and tests can inspect text
and style independently without an ANSI stripper.

`RawAnsi` exists for fragments that genuinely arrive pre-styled — tool output
that already carries escapes. Markdown deliberately does *not* arrive this way:
`markdown.rs` parses into `Styled` spans carrying semantic `Style`, so themes
apply and wrapping stays correct.

### Regions: the cement/live split

```rust
pub enum Region { Cement, Live, Palette, InputChrome, InputContent, Status }
```

This is the central concept of the framework. Every rendered line is either:

- **`Cement`** — durable transcript. Emitted into native terminal scrollback
  **exactly once**, then never touched again. Carries a `cement_id`.
- **everything else** — the *live tail*: the volatile block redrawn every
  frame (running output, palette, composer, status line).

```text
  ┌─ terminal ────────────────────────────┐
  │ … older cement, scrolled off …        │  ← native scrollback,
  │                                       │    owned by the terminal
  │ cement: user prompt          id=41    │
  │ cement: assistant reply      id=42    │  ← written once
  │ cement: (separator)          id=42    │
  ├───────────────────────────────────────┤
  │ live:   ▌streaming response…          │  ← rewritten every frame
  │ palette:  /model  /agent  /clear      │
  │ inputchrome: ┌─────────────────────┐  │
  │ inputcontent:│ > type here_        │  │  ← caret claimed here
  │ status:   gpt-5 · build · 12k       │
  └───────────────────────────────────────┘
```

The payoff is that transcript history is *real* scrollback. The application
never repaints it, so native selection, mouse scroll, and the terminal's own
search all work on it.

### Two frame types, deliberately

`Frame` (frame.rs) is what an application compositor produces. `RenderFrame`
(render.rs) is what the driver consumes. The split exists so the compiler stage
can be pure and characterizable: `RenderFrame` carries no watermark and no
history, only lines, a relative cursor anchor, and the viewport it was compiled
against.

```rust
pub struct RenderFrame {
    pub lines: Vec<RenderLine>,
    pub cursor: Option<CursorTarget>,   // rows_up + column, relative
    pub viewport: Size,
}
```

The cursor is stored as **`rows_up` from the last live row**, not an absolute
position. A relative anchor survives the block moving down the screen as cement
accumulates; an absolute one would have to be recomputed on every append. The
absolute paths resolve it against `InlineViewport` at emission time.

---

## The application contract

An application supplies three things. Nothing else is required, and the
framework calls nothing back.

**1. A reducer** — the whole input boundary:

```rust
pub enum UiEvent<A> { Key(Key), Paste(String), Resize{..}, Tick, App(A) }

pub trait Reducer {
    type Event;
    type Effect;
    fn reduce(&mut self, event: Self::Event) -> Vec<Self::Effect>;
}
```

`Key` is normalized away from crossterm, so the model never names a backend
type. `App(A)` is the escape hatch the framework never inspects: Pluto puts
engine events there. Effects are returned for the application shell to execute —
the framework performs no I/O on the application's behalf.

**2. Views** — pure layout appenders:

```rust
pub trait View<E, Out = ()> {
    fn render(&self, ctx: &mut ViewContext<'_, E>) -> Out;
}
```

`ViewContext` holds the environment **by value** (`env: E`, expected to be a
small `Copy` bundle of borrows) plus the accumulating `lines`. A view may push
lines and claim the caret; it cannot mutate application state, because it only
ever sees `E`. The `Out` parameter lets a view hand facts back to the
compositor — Pluto's transcript reports whether it emitted a separator — so
views never need a shared mutable side channel.

Dispatch is entirely static. There is no widget registry, no `dyn View`, and no
retained view tree: each frame is composed from scratch by application code
calling `render` in the order it wants.

**3. Behaviors** — key handling for interactive regions:

```rust
pub trait Behavior {
    type State: ?Sized; type Env: ?Sized; type Effect;
    fn handle(&self, key: Key, state: &mut Self::State, env: &Self::Env) -> Vec<Self::Effect>;
}
```

### Assembly

`FrameBuilder` closes the loop, deriving the two facts the driver needs:

```rust
FrameBuilder::new()
    .cement_live(bool)          // promote the live block into history
    .fallback_caret(Option<Caret>)
    .finish(ctx)                // -> Frame
```

`live_height` is the count of non-`Cement` lines. The caret comes from
`derive_caret`, which finds the **last `InputContent` line** and measures its
distance up from the bottom of the live block. Views claim the caret by setting
`ctx.caret_column`; a view that does not claim it leaves it `None`, and exactly
one view claiming it is the invariant.

---

## Scrollback planning: the append-once watermark

`plan_scrollback` splits a compiled frame into rows to append and rows to
redraw. It is the only stateful part of the pure pipeline, and its state is two
integers:

```rust
pub struct EmissionState {
    pub emitted_cement: u64,   // highest cement_id fully or partly emitted
    pub emitted_rows: usize,   // rows already emitted for THAT id
}
```

The row counter is not redundant. Layout may append a separator row to a cement
block *after* that block's content rows were already emitted — so "have I
emitted id 42?" is not a yes/no question. Tracking `(id, rows)` lets the second
pass emit only the new row.

```text
 frame N       cement 41 [2 rows]  cement 42 [3 rows]  live…
               └─ emitted ──────┘  └─ emitted ─────┘
               watermark = (42, 3)

 frame N+1     cement 41 [2 rows]  cement 42 [4 rows]  live…
                                              ▲
                                   separator appended to 42
               append = [that one row]     watermark = (42, 4)
```

Note what this is *not*: it never diffs frame against frame to decide what is
durable. Durability is declared by the application through `Region::Cement` and
`cement_id`, and the watermark only remembers how far it has gotten.

`complete_emission_state` computes the watermark for a whole frame in one pass;
the driver uses it after a reflow, where everything on screen was just rewritten
from the canonical model.

---

## The driver: three repaint strategies

`FrameDriver::render` picks the cheapest correct path. This is where most of the
crate's subtlety lives.

```text
                    plan.append empty?
                         │
              ┌── no ────┴──── yes ──┐
              │                      │
              │            live rows > viewport height?
              │                 │            │
              │               yes           no
              │                 │            │
              │                 │     same live count,
              │                 │     both cursors known?
              │                 │       │          │
              │                 │      yes         no
              ▼                 ▼       ▼          ▼
        render_explicit   render_explicit  surgical  render_full
         (absolute)                      (in-place)  (relative)
```

| Path | When | How |
|---|---|---|
| **surgical** | no new cement, live height unchanged, fits viewport, both cursors known | rewind to live top, skip to first row whose *encoded bytes* differ, rewrite only changed rows |
| **relative** (`render_full`) | no new cement, fits viewport | rewind, `Clear(FromCursorDown)`, re-emit whole body |
| **absolute** (`render_explicit`) | new cement, or live block taller than viewport | place the block via `InlineViewport`, scroll cement into history under an explicit `SetScrollRegion`, clip overflowing live rows |

**Why the overflow condition matters.** Both relative paths advance with
`NewLine` outside any scroll region. A live block taller than the viewport would
therefore scroll its own head into native scrollback, where the next frame's
rewind can never reclaim it — leaving the block repainted below its own leaked
rows. The absolute path clips instead, which is what the geometry already
intends. This is a correctness routing rule, not an optimization.

**Why compare encoded bytes.** `render_surgical` finds the first changed row via
`encode_line(left) != encode_line(right)`, not span equality: two different span
structures that encode identically produce no visible change and must not
trigger a rewrite.

### Render intents

```rust
pub enum RenderIntent { Update, ResizePreview, ResizeReflow }
```

- **`Update`** — the ordinary path above.
- **`ResizePreview`** — read-only and live-only (`render_explicit` with empty
  history). While a drag is in flight, the transcript is not rewritten.
- **`ResizeReflow`** — the settled resize: purge visible screen *and*
  scrollback, then replay cement from the canonical model at the new width, so
  native history reflows correctly. Capped by `resize_reflow_max_rows`
  (default `Some(10_000)`) to bound the replay.

`on_resize()` only sets `pending_resize`; reconciliation happens on the next
render, which coalesces a burst of resize events into one reflow.

### Every path is a transaction

```rust
BeginSynchronizedUpdate → HideCursor → [work] → ShowCursor → EndSynchronizedUpdate → flush
```

The synchronized-update pair (delegated to crossterm's
`terminal::BeginSynchronizedUpdate` / `EndSynchronizedUpdate`) makes a
multi-command repaint atomic to the terminal, so no partial frame is ever
displayed. On error the scroll region is reset before unwinding — a leaked
`DECSTBM` would corrupt every later frame, including after the process exits.

---

## Inline viewport geometry

`InlineViewport` answers one question: *where on screen does the live block go?*

```text
 startup, shell cursor at row 2      after 2 cement appends
 ┌──────────────────┐                ┌──────────────────┐
 │ $ ls             │ ← shell output │ $ ls             │
 │ $ pluto          │   (never       │ $ pluto          │
 │ ▛ live block     │    painted     │ cement row       │
 │ ▙                │    over)       │ cement row       │
 │                  │                │ ▛ live block     │
 │                  │                │ ▙                │
 └──────────────────┘                └──────────────────┘
   shell_floor = 2                     top = floor + cement_rows
```

The block **follows content down** the screen and only pins to the bottom once
the transcript genuinely fills the terminal — `top` is `cement_rows` clamped
between `shell_floor` and `max_top`. A fresh pane therefore keeps the composer
near the top instead of jumping to the bottom of a mostly-empty screen.

`shell_floor` is a hard floor so startup never paints over shell output above
Pluto. A settled resize rebuild purges and resets the floor to zero
(`layout_after_purge`).

Three subtleties worth knowing:

- **`reclaim_vacated_live_rows`** — closing a palette shrinks the live region by
  several rows while the same frame may add only one cement row. The cumulative
  anchor would reserve the whole vacated band and leave a visible blank gap, so
  placement (not the canonical cement cursor) is compacted.
- **shrink repair** — when the live block grows, rows between the new and old
  tops still hold un-evicted cement that the live write would clobber, creating
  a transcript hole. Those rows are scrolled out in scroll order *first*.
- **`inline_content_width` reserves the final column.** Writing into the last
  column puts xterm-compatible terminals into wrap-pending state; a later width
  change can then reflow volatile rows into native scrollback before the
  application even receives `SIGWINCH`.

---

## The terminal boundary

```rust
pub trait Backend {
    type Error;
    fn command(&mut self, command: TerminalCommand) -> Result<(), Self::Error>;
    fn write(&mut self, line: &RenderLine) -> Result<(), Self::Error>;
    fn flush(&mut self) -> Result<(), Self::Error>;
}
```

Line content flows **only** through `write`, as structured `RenderLine`s —
never as opaque pre-styled strings and never inside a command. Cursor and screen
state flow through `command`. The driver never queries terminal size: frames
arrive pre-compiled with explicit dimensions, which is what makes the whole
pipeline testable without a terminal.

`TerminalCommand::NewLine` is a real CRLF, not a cursor-only `CNL`. At the
bottom of a region that distinction is what actually scrolls content into
scrollback, and the natural-scroll main-buffer contract depends on it.

`VirtualTerminal` is a genuine in-memory emulator — cursor, scroll region,
clear semantics, scrollback, and double-width character folding (a wide char
occupies two cells and the continuation cell is never emitted as its own
blank). Because it implements the same `Backend`, tests drive the *production*
driver rather than a test double of it. Its operation log (`last_ops`) is
opt-in, since cloning every write would distort the benchmark workload.

---

## Supporting modules

**`text.rs`** — span-aware wrapping. `wrap_styled` flattens differently-inked
spans to text, wraps once, then re-applies inks by byte offset, so a headline
breaks in identical places regardless of how many colors it carries.
`trim_trailing_blank_rows` removes only *trailing* blank rows, preserving
internal paragraph spacing that streamed text depends on.

**`theme.rs`** — `Theme` is eight semantic colors (32 bytes of `Copy` fields).
`ThemeCatalog` loads bundled and user palettes and returns a typed error for an
unknown bundled slug. CLI configuration and startup recovery policy belong to
`pluto-cli`; this crate owns the rendering palette and its file format. The CLI
may use the hard-coded dark palette only as an explicit startup fallback when
bundled assets are unavailable.

**`markdown.rs`** — `render(markdown, width, theme) -> Vec<Row>` where
`Row = Vec<Span>`, walking a `pulldown-cmark` pull parser with `syntect` for
fenced code. Gated behind the **default-off `markdown` feature**, which is why
the test gate requires `--all-features`; without it these tests do not compile.

---

## Testing

```
cargo test -p pluto-tui --all-features --all-targets
```

Both flags are load-bearing. `--all-features` compiles the markdown tests;
`--all-targets` runs `examples/todo.rs`, the application-independence
acceptance test. A change that passes only without them has not been tested.

The layering means most behavior is provable below the terminal: view logic
against `ViewContext`, planning against `EmissionState`, geometry against
`InlineViewport`, and full repaint sequences against `VirtualTerminal`. Real
terminal tests (tmux, in `pluto-cli/tests/`) are reserved for what genuinely
needs a real terminal — key translation, process lifecycle, native reflow.

---

## Scope: main buffer only

This framework renders into the main buffer, unconditionally. There is no
screen-mode switch, no capability negotiation, and no alternate-screen support
anywhere in the crate.

That is a deliberate scope, not an oversight. `ScreenMode`,
`TerminalCapabilities`, and `FramePresentation::Fullscreen` previously existed
as unconsumed placeholders for it — none was ever constructed, and the two
compositor branches that read `Fullscreen` were unreachable. They were removed
rather than left to rot, per the dead-code rule in `AGENTS.md`.

A second screen — modal dialogs, confirmation prompts, selection lists that
genuinely own the viewport — would need alternate-screen support that no part
of this crate implements. Adding it means designing the mode boundary against a
real consumer, not restoring the placeholder types.
