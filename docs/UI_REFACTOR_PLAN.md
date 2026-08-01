# Pluto CLI UI Refactor Plan (Event-Driven)

## Goal
Fix 9 bugs in `pluto-cli` UI and restructure the renderer so adding new visual features is a `LiveRegion` method edit, not a hunt through cursor-escape code. Done *before* the FSM `transition()` / `run_loop` implementation so the FSM work has a trustworthy testing vehicle.

## Locked Decisions
- **Model**: event-driven. The CLI receives `AgentEvent`s and renders directly — no `AgentState`, no `AgentPhase`, no parallel FSM, no `view()` function.
- **`LiveRegion` holds display state** (`CurrentDisplay` enum) — this is rendering state ("what's on screen now"), not domain state. It drives cursor math and redraws, nothing else.
- **`AgentPhase` is deleted entirely.** The CLI holds no domain state.
- **`App::handle_event` is deleted.** Events dispatch directly to `LiveRegion` methods.
- **CLI never touches `AgentInput`.** Frontends call `agent.prompt(text)` / `agent.cancel()` — the engine's public API. `AgentInput` and `input_tx` are private to the engine.
- **Bug 3** (content taller than terminal): cement-when-taller. Single invariant, no moving boundary.
- **Bug 8** (80ms tick wakes idle select!): separate tick task sending `UiMsg::Tick` into a unified channel.
- **Order**: before FSM `transition()` / `run_loop` implementation.
- **Dead deps**: drop `tui-markdown` only (done — Phase 0 complete).
- **`UiMsg` location**: `main.rs` (driver concern, not rendering concern).
- **Tick task**: always emit `Tick` every 80ms; main loop gates redraw on whether `LiveRegion` is busy.
- **Markdown rendering**: keep `termimad::MadSkin::term_text` for `Streaming` rendering; `unicode-width` used only for line-count accounting in `LiveRegion`.
- **`start_thinking()`**: called from the submit-input path in `main.rs` (the CLI's own action — "I sent a message, the agent is now thinking"). Not an `AgentEvent` — the CLI doesn't need the engine to echo it back.

## Architecture

```
┌──────────────────────────────────────────────────────────────────────┐
│  Engine emits AgentEvent (unchanged):                                │
│    TextChunk | ReasoningChunk | ToolStarted | ToolResult |            │
│    StreamUsage | TurnComplete | Error                                 │
└────────────────────────────┬─────────────────────────────────────────┘
                             │ event_rx (mpsc<AgentEvent>)
                             ▼
┌──────────────────────────────────────────────────────────────────────┐
│  main.rs (driver loop)                                               │
│    UiMsg { Key(KeyEvent), Agent(AgentEvent), Tick }                   │
│                                                                      │
│       crossterm events ──┐                                           │
│       agent events   ────┼──> mpsc<UiMsg> ──> single select! arm     │
│       tick task      ────┘                                           │
│                                                                      │
│    On AgentEvent:  one-liner dispatch → live_region.on_*(...)        │
│    On Key:         app.push_char / app.submit_input / cancel         │
│    On Tick:        live_region.tick()                                 │
│    On Enter:       agent.prompt(text).await + live_region.start_thinking() │
│    On Ctrl-C:      agent.cancel().await                               │
└────────────────────────────┬─────────────────────────────────────────┘
                             │
                             ▼
┌──────────────────────────────────────────────────────────────────────┐
│  LiveRegion (the only stateful UI object)                             │
│  ┌────────────────────────────────────────────────────────────────┐  │
│  │ out: BufWriter<Stdout>                                         │  │
│  │ last_lines: u16         // rows in the live content region    │  │
│  │ last_input_lines: u16   // rows in the input bar              │  │
│  │ tick: usize             // spinner frame counter              │  │
│  │ input_tokens: u32                                           │  │
│  │ output_tokens: u32                                          │  │
│  │ current: CurrentDisplay  // what's on screen right now        │  │
│  └────────────────────────────────────────────────────────────────┘  │
│                                                                      │
│  enum CurrentDisplay {                                               │
│      Empty,                                                          │
│      Thinking,                    // spinner only                     │
│      Streaming(String),           // accumulating assistant text      │
│      Reasoning(String),           // accumulating reasoning text      │
│      ToolRunning { name, args }, // tool in flight + spinner         │
│  }                                                                   │
│                                                                      │
│  Event methods (each: erase live region, cement if needed, redraw):  │
│    start_thinking()              // submit_input → spinner           │
│    on_text_chunk(&str)           // Thinking→Streaming or append      │
│    on_reasoning_chunk(&str)      // Thinking→Reasoning or append      │
│    on_tool_started(name, args)   // cement current, show tool        │
│    on_tool_result(output)        // cement tool result, → Thinking    │
│    on_turn_complete()            // cement current, → Empty           │
│    on_error(msg)                 // discard current, show error      │
│    on_usage(input, output)       // update token counters             │
│    tick()                        // advance spinner if busy           │
│    redraw_input(&str)            // erase input rows, redraw          │
└──────────────────────────────────────────────────────────────────────┘
```

`CurrentDisplay` is rendering state, not domain state. It exists so `LiveRegion` knows what to erase/redraw on tick and resize. It is NOT a parallel FSM — it has no transition table, no persistence, no control flow. It's just "what pixels are on screen."

## Bug → Fix Map

| # | Bug | Fix location |
|---|-----|--------------|
| 1 | Off-by-one in `draw_input` line count (`(prompt_len / width) + 1`) | `LiveRegion::redraw_input` uses `(display_width.saturating_sub(1)) / width + 1` |
| 2 | `chars().count()` not display width (CJK/emoji/wide chars) | `LiveRegion` uses `unicode_width::UnicodeWidthStr`; word-wrap via `unicode-segmentation` |
| 3 | Content taller than terminal → ghost text (MoveUp clamps at top of visible, not scrollback) | `LiveRegion` methods check before redraw: if `frame_height + input_lines > terminal_height`, cement current content and start fresh |
| 4 | No terminal-height awareness | same as bug 3 |
| 5 | `print_finalized` doesn't redraw input bar | `LiveRegion` cement methods always re-emit the input bar |
| 6 | `render_themed_block` count/output mismatch | `LiveRegion` computes line count from the rendered output (post-termimad), not from pre-rendered text |
| 7 | `cancel_or_quit` aborts the FSM driver (`handle.abort()`) | `app.rs::cancel_or_quit` drops the `handle.abort()` call; calls `agent.cancel()` instead. `Agent::cancel()` sends `AgentInput::CancelRequested` internally. Falls back to `should_quit` only if `Idle` (already correct) |
| 8 | 80ms tick wakes select! every iteration when idle | spawn `tokio::spawn(tick_task)` sending `UiMsg::Tick` into the unified channel |
| 9 | Public `App` fields mutated from `main.rs` directly | deferred to Tier C — noted as follow-up. `App` is now very thin (just `input`, `tokens`, `should_quit`, `agent_task`) so Tier C may be trivial. |

## File Layout

```
pluto-cli/src/
├── app.rs            (delete AgentPhase, handle_event, take_finalized, has_content, is_busy, phase, session_id; keep App as thin data: input, tokens, should_quit, agent_task + push_char/pop_char/submit_input/cancel_or_quit)
├── main.rs           (UiMsg enum, tick task spawn, unified select! over mpsc<UiMsg>, event dispatch to LiveRegion)
├── ui/
│   ├── mod.rs        (Renderer: thin shell, owns LiveRegion + theme + skin; delegates everything to LiveRegion)
│   ├── live.rs       (NEW — LiveRegion: CurrentDisplay enum, event methods, cursor math, erase/cement/redraw)
│   └── util.rs       (drop count_rendered_lines & to_raw; replace with unicode-width-based helpers)
```

**Deleted files/types:**
- No `view.rs` — no pure `view()` function
- No `Frame`/`Row`/`Span` DTOs
- No `AgentPhase` enum
- No `App::handle_event` / `App::take_finalized` / `App::has_content` / `App::is_busy`

## `App` after the refactor

```rust
pub struct App {
    pub input: String,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub should_quit: bool,
    pub agent_task: Option<tokio::task::AbortHandle>,
}
```

That's it. `session_id` moved to `main.rs` local (it was never read by `App`). `phase` deleted — `LiveRegion` holds display state. `handle_event` deleted — `main.rs` dispatches events to `LiveRegion` directly.

## Event dispatch in `main.rs`

```rust
match event {
    AgentEvent::TextChunk(s)      => live_region.on_text_chunk(&s)?,
    AgentEvent::ReasoningChunk(s) => live_region.on_reasoning_chunk(&s)?,
    AgentEvent::ToolStarted { name, args, .. } => live_region.on_tool_started(&name, &args)?,
    AgentEvent::ToolResult { output, .. }      => live_region.on_tool_result(&output)?,
    AgentEvent::TurnComplete      => live_region.on_turn_complete()?,
    AgentEvent::Error(e)          => live_region.on_error(&e)?,
    AgentEvent::StreamUsage { input_tokens, output_tokens } => {
        app.input_tokens += input_tokens;
        app.output_tokens += output_tokens;
        live_region.on_usage(app.input_tokens, app.output_tokens);
    }
}
```

No `App::handle_event`. No `AgentPhase`. No `take_finalized`. No `AgentInput` import. The match is a flat dispatch — one line per event variant. The CLI calls `agent.prompt(text)` / `agent.cancel()` for user actions; it never constructs or sends `AgentInput`.

## `LiveRegion` event method semantics

Each `on_*` method follows the same pattern:
1. Read `self.current` to know what's on screen.
2. Erase the live region (`move_up(last_lines)` + `clear_from_cursor_down`).
3. If the current display has cementable content (streaming text, reasoning, tool result), write it to scrollback (it's now "above" the live region).
4. Update `self.current` to the new display state.
5. Render the new live region content.
6. Re-render the input bar.
7. Flush.
8. Update `last_lines` to the new row count.

### Transition map (display state, not domain FSM)

```
current              + event              → new current          + cement
─────────────────────────────────────────────────────────────────────────
Empty                + start_thinking()   → Thinking              (nothing)
Empty                + on_text_chunk(s)  → Streaming(s)          (nothing)
Empty                + on_error(msg)     → Error(msg)            (nothing)
Thinking            + on_text_chunk(s)  → Streaming(s)          (discard spinner)
Thinking            + on_reasoning(s)   → Reasoning(s)          (discard spinner)
Thinking            + on_tool_started   → ToolRunning{name,args}(nothing)
Thinking            + on_turn_complete  → Empty                 (nothing)
Thinking            + on_error(msg)     → Error(msg)            (discard spinner)
Streaming(s)        + on_text_chunk(t)  → Streaming(s+t)       (re-render)
Streaming(s)        + on_reasoning(t)   → Reasoning(t)          (cement s)
Streaming(s)        + on_tool_started   → ToolRunning{name,args}(cement s)
Streaming(s)        + on_turn_complete  → Empty                 (cement s)
Streaming(s)        + on_error(msg)     → Error(msg)            (discard s)
Reasoning(s)        + on_reasoning(t)   → Reasoning(s+t)       (re-render)
Reasoning(s)        + on_text_chunk(t)  → Streaming(t)          (cement s)
Reasoning(s)        + on_tool_started   → ToolRunning{name,args}(cement s)
Reasoning(s)        + on_turn_complete  → Empty                 (cement s)
Reasoning(s)        + on_error(msg)     → Error(msg)            (discard s)
ToolRunning{n,a}    + on_tool_result(o) → Thinking              (cement tool result)
ToolRunning{n,a}    + on_error(msg)     → Error(msg)            (discard tool)
Error(msg)          + start_thinking()  → Thinking              (discard error)
Error(msg)          + on_text_chunk(s)  → Streaming(s)          (discard error)
```

This is NOT a parallel FSM — it's a lookup table for "how to update the screen." There's no `transition()` function, no persistence, no control flow. `LiveRegion` just reacts.

## Phases (scaffolding only — you fill bodies; I unlock only where you ask)

| Phase | What | Touches | Unlock? |
|-------|------|---------|---------|
| 0 | Drop `tui-markdown` from `Cargo.toml`; add `unicode-width = "0.2"`, `unicode-segmentation = "1"`; verify build | `Cargo.toml` | **done** (full, mechanical) |
| 1 | `live.rs`: `CurrentDisplay` enum + `LiveRegion` struct with `new()` + all event methods (`on_text_chunk`, `on_reasoning_chunk`, `on_tool_started`, `on_tool_result`, `on_turn_complete`, `on_error`, `on_usage`, `start_thinking`, `tick`, `redraw_input`) — all `todo!()` | new file | scaffold |
| 2 | `ui/mod.rs`: shrink `Renderer` to own `LiveRegion` + theme + skin; delegate `draw`/`print_finalized`/`cement_input` to `LiveRegion`; delete `render_phase`/`render_themed_block`/`draw_spinner`/`draw_input`/`erase_live_region` | existing file | scaffold |
| 3 | `util.rs`: drop `count_rendered_lines`/`to_raw`; replace with `unicode-width`-based `display_width(s) -> u16` and `count_lines(s, width) -> u16` | existing file | scaffold |
| 4 | `app.rs`: delete `AgentPhase`, `handle_event`, `take_finalized`, `has_content`, `is_busy`, `phase`, `session_id`; shrink `App` to `input`/`tokens`/`should_quit`/`agent_task` + `push_char`/`pop_char`/`submit_input`/`cancel_or_quit` (drop `handle.abort()`) | existing file | scaffold |
| 5 | `main.rs`: `UiMsg` enum (`Key`/`Agent`/`Tick`); spawn tick task (80ms interval, always emits); unify crossterm + agent + tick into single `select!` over `mpsc<UiMsg>`; event dispatch to `LiveRegion`; `agent.prompt(text)` + `live_region.start_thinking()` on Enter; `agent.cancel()` on Ctrl-C | existing file | scaffold |
| 6 | Tests: `LiveRegion` event methods tested with a `MockWriter` (no terminal needed) — assert `current` transitions + `last_lines` tracking | new test file | scaffold |
| 7 | Verify: `cargo check --workspace --tests`, `cargo test`, manual run | — | full (verification only) |

## Risks & Mitigations

| Risk | Mitigation |
|------|-----------|
| Termimad output width math disagrees with `unicode-width` accounting → ghost text returns | Phase 6 tests compare `LiveRegion::last_lines` against termimad-rendered output for representative markdown strings (CJK, emoji, wide chars) |
| Cement-when-taller (bug 3) fires mid-stream and visually "jumps" | Single live region per turn is the existing UX; the boundary just becomes well-defined. Acceptable; revisit if it looks bad in manual test |
| Tick task floods the channel when idle (always emits) | `Tick` is a 1-byte enum; channel capacity 64; loop drops ticks when `!is_busy()`. Negligible cost |
| `LiveRegion` is stateful — harder to unit test than a pure `view()` | `LiveRegion` takes a generic `W: Write` (not hardcoded `Stdout`); tests inject `MockWriter` and assert on `current` + `last_lines`. The statefulness is the display enum + two counters — trivial to assert. |
| `CurrentDisplay` looks like `AgentPhase` renamed | It's NOT a parallel FSM: no transition table, no persistence, no control flow. It's "what's on screen" for cursor math. The overlap with `AgentPhase` is cosmetic; the semantics are different. |

## Follow-ups (out of scope for this pass)
- **Tier C**: `App` encapsulation — private fields, `App::handle_key`, `App::handle_tick`. `App` is now so thin that this is trivial. Do after the FSM refactor lands.
- **Remove `cancel_or_quit()` abort fallback** — already noted in FSM plan; comes for free once `run_loop` handles `CancelRequested`.
- **Drop `unicode-width 0.1`** (still pulled by `termimad`) — only if termimad ever upgrades. Not worth a pin.
- **Fixed status bar** — if wanted later, `LiveRegion` grows a `pinned: Vec<Row>` field that's always redrawn below content + above input. The `Frame { content, pinned }` split from the earlier discussion applies here, but only if/when needed.
