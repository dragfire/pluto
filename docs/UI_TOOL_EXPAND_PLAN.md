# Plan: tool output truncation + expand-by-append (`ctrl+o`, `/expand`)

Implements Option 1 from the design discussion: tool output bodies are
truncated at render time; expansion appends the full output as a **new**
cemented block. Works with the append-only scrollback architecture — no
mutation of cemented lines, no mouse, no changes to `term.rs`.

## Why append-only expansion (context for the implementer)

Cemented transcript lines are emitted once into terminal scrollback and can
never be redrawn (`repaint` watermark). Mouse clicks are unusable: viewport
rows cannot be mapped back to transcript items because the amount of
scrollback above the viewport is unknown. So expansion is keyboard-driven and
produces *new* cement lines below; the truncated original stays as-is. The
existing invariants (scrollback append-only, watermark monotonicity) hold by
construction — expansion is just another cement.

## Rendering (target look, transcript layout)

```
✓ bash(cargo clippy --all-targets -- -D warnings)
  warning: unused variable `sig` in src/signer.rs:22
  warning: `pluto-engine` generated 1 warning
  … +10 lines · ctrl+o to expand
```

After `ctrl+o`:

```
↳ bash(cargo clippy --all-targets -- -D warnings) — full output
  warning: unused variable `sig` in src/signer.rs:22
    --> src/signer.rs:22:9
  … (all lines, same 2-space muted indent)
```

## Changes

### 1. `model.rs` — new content variant + reducer

- Add `LiveContent::ToolExpanded { name: String, args: String, output: String }`
  (no `status` — the header glyph `↳` is neutral; the original summary line
  already carries ✓/✗).
- `Screen::expand_latest_tool(&mut self) -> bool`: scan `self.cemented`
  **backwards** for the first `ToolComplete` whose output exceeds
  `MAX_TOOL_BODY_LINES`; if found, push a new `CementedItem` (normal
  `next_cement_id`) with `ToolExpanded { name, args, output }` cloned from it
  and return `true`; else `false` (caller stays silent — no status flash).
- `Screen::expand_tool(&mut self, n: usize) -> bool`: same but for the n-th
  (1-based) truncated tool in chronological order, for `/expand <n>`.
- Truncation count helper: `fn truncated_tools(&self) -> Vec<&CementedItem>` —
  items that are `ToolComplete` with `output.lines().count() > MAX_TOOL_BODY_LINES`.
- `pub const MAX_TOOL_BODY_LINES: usize = 10;` in `model.rs` (single source;
  `view.rs` imports it).

### 2. `view.rs` — truncation + expanded rendering

- `render_tool` (transcript layout only — zen already suppresses bodies):
  after wrapping rules as today, if `output.lines().count() > MAX_TOOL_BODY_LINES`
  render the first 10 body lines (2-space muted indent as now), then a hint
  line: `  … +{remaining} lines · ctrl+o to expand` (muted).
  Truncate on **source** lines, then wrap each rendered line as today (a
  single very long source line may still exceed 10 rendered rows — accepted,
  documented in a comment).
- `render_item`: new arm for `ToolExpanded` → header
  `↳ {name}({args}) — full output` in `theme.tool_call`, then the full body
  with the same 2-space muted indent, **in both layouts** (explicit user
  request overrides zen's summary-only rule). Add a comment stating that
  exception.
- Summary line index: when a `ToolComplete` is truncated, prefix its summary
  with `#{n} ` (n = 1-based ordinal among truncated tools, computed in
  `layout()` where the whole cemented list is visible — pass it into
  `render_tool` as `truncated_ordinal: Option<usize>`). Keeps `/expand <n>`
  discoverable. Untruncated tools get no number.
- The `… +N lines` hint and the `#n` go through `themed_wrapped`/`styled` like
  everything else — width-bound invariant must hold.

### 3. `main.rs` — keybind + slash command

- `ctrl+o` (`KeyCode::Char('o')` + CONTROL, alongside the existing
  ctrl+t/ctrl+l arms): `if screen.expand_latest_tool() { needs_draw = true; }`.
  Silent no-op when nothing is truncated.
- `/expand` and `/expand <n>`: intercept in the `Enter` handler **before**
  `submit_input()`/db persist/`runner.prompt` — when
  `screen.input.trim()` matches, clear the input, call
  `expand_latest_tool()` / `expand_tool(n)`, set `needs_draw`, and do not send
  to the agent. (UI commands must not reach the LLM or the history db.)
- Update the ctrl+c/ctrl+t/ctrl+l area comments if any list keybinds.

### 4. Tests

- `view.rs` goldens: add a tool with >10-line output to `canonical_screen`
  (or a second canonical) — snapshot truncation hint + `#n`; one
  `ToolExpanded` item — snapshot the full-output block in both layouts.
- `model.rs` unit tests: `expand_latest_tool` picks the *most recent*
  truncated tool, returns false when none; `expand_tool(2)` picks the right
  ordinal; expansion increments cement ids normally.
- proptest: add `Step::Expand` to `test_utils::step_strategy`/`apply`
  (calls `expand_latest_tool`) — the existing append-only/no-loss invariants
  then cover expansion for free.
- `jump_regression::input_box_never_jumps_up_mid_turn` should pass unchanged;
  expansion only happens between turns (user keypress), not mid-stream.
- Manual smoke: `cargo run -p pluto-cli -- --mock-playback` on
  `fixtures/stress-mix.jsonl` (the 9KB clippy dump) → truncated view, then
  ctrl+o.

## Acceptance

- `cargo test -p pluto-cli` green; `PROPTEST_CASES=1024` green; clippy clean
  in changed files; `cargo fmt`.
- Goldens reviewed (`cargo insta review`) and committed.
- No changes in `term.rs`, no changes to the repaint protocol, no new
  dependencies.

## Pitfalls

- **Do not** mutate the original cemented item or renumber ids — expansion is
  a new item or the watermark emits garbage.
- The `#n` ordinal must be stable within a frame and computed from the full
  cemented list, not per-item — compute in `layout()`, not `render_tool`.
- `expected_content` (test_utils): `ToolExpanded` adds tokens too — reuse the
  ToolComplete arm (name + output lines, gated on layout? NO: expanded body
  renders in zen too, so gate on variant, not layout).
- Intercepting `/expand` after db persist would leak UI commands into
  session history — intercept before everything.
