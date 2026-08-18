# Plan: slash-command palette (`/theme`, `/layout`) with keyboard selection

Implements a dropdown palette for slash commands, rendered as a new live-region
slice above the input box. First commands: `/theme dark|light`,
`/layout zen|transcript`. Keyboard-only (no mouse), consistent with the
append-only inline architecture.

## Why this fits (context for the implementer)

The frame is a flat list of region-tagged lines; the live region is redrawn
every frame and the caret is derived structurally from line positions
(`derive_caret`). A dropdown is therefore just a new `Region::Palette` slice
inserted before the input box: zero changes to `term.rs`, zero changes to the
repaint protocol, and caret math automatically accounts for the extra lines.

Decisions (confirmed with owner): namespaced commands (`/theme dark`,
`/layout zen`); `Enter` executes the highlighted candidate while the palette
is open; palette opens on any input starting with `/` (bare `/` lists all
commands — doubles as discoverability).

## Target look (transcript layout)

```
▸ theme dark    switch to the dark theme (kanagawa)      ← selected: reversed video
  theme light   switch to the light theme (lotus)
  layout zen    distraction-free mode
╭──────────────────────────────────────────────╮
│ › /theme d▊                                  │
╰──────────────────────────────────────────────╯
```

## Changes

### 1. `model.rs` — command registry + palette state

```rust
/// A slash command the palette can offer and execute.
pub struct SlashCommand {
    pub name: &'static str,        // "theme dark", "layout zen"
    pub summary: &'static str,     // one-line description for the palette row
}

/// The registry, in display order. v1:
///   theme dark, theme light, layout zen, layout transcript
pub const SLASH_COMMANDS: &[SlashCommand] = &[ ... ];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaletteState {
    pub selected: usize,
}
```

`Screen` gains `palette: Option<PaletteState>` (private, with methods) and:

- `palette_candidates(&self) -> Vec<&'static SlashCommand>` — `Some` logic:
  open iff `self.input.starts_with('/')`; candidates = registry entries whose
  `name` starts with `input[1..].trim_start()`'s typed prefix (prefix match on
  the full candidate name; `/theme d` matches `theme dark`). Returns empty vec
  when nothing matches (palette still renders a "no matches" row — see view).
- Key reducers, each a no-op when the palette is closed:
  `palette_up()`, `palette_down()` (wrap-around),
  `palette_dismiss()` (sets `None`),
  `palette_selected_command(&self) -> Option<&'static SlashCommand>`.
- `push_char`/`pop_char` must refresh `self.palette` (open when input starts
  with `/`, clamp `selected` to the candidate count, close when the prefix no
  longer starts with `/`). Centralize: `fn refresh_palette(&mut self)` called
  from both, so state can't drift.
- `execute_selected_or_input(&mut self) -> Option<CommandEffect>`:
  if the palette is open and a candidate is selected → that command; else if
  `input.trim()` parses as a command → that; else `None` (normal prompt).
  Parses by exact `name` match on `input.trim_start_matches('/').trim()`.

```rust
pub enum CommandEffect {
    SetTheme(String),      // "dark" | "light" — main.rs owns Theme construction
    SetLayout(UiLayout),
}
```

`Screen::apply_effect(&mut self, effect: &CommandEffect)` applies `SetLayout`
itself (and returns whether anything changed); `SetTheme` is handled in
main.rs (the screen doesn't own the theme).

### 2. `view.rs` — `Region::Palette`

- New `Region::Palette` variant (doc: dropdown candidate rows; part of the
  live region, redrawn every frame).
- In `layout()`, after the live content and before the input spacer:
  if `screen.palette` is open, render one row per candidate:
  - marker: `▸ ` on the selected row, two spaces otherwise;
  - `name` in `theme.user`, padded to the widest candidate name + 2 spaces;
  - `summary` in `theme.muted`;
  - selected row: whole row `.reverse()` (crossterm `Stylize::reverse`) —
    verify against the crossterm 0.29 API before writing;
  - zero candidates: one muted row `  no matching command`.
- Rows must respect the width-bound invariant: truncate (don't wrap) palette
  rows to `width` — a dropdown row is one terminal line by definition. Use
  display-width truncation with a trailing `…`.
- Zen layout: palette renders identically (no box to clash with).

### 3. `term.rs` — nothing

`Region::Palette` lines are non-Cement lines; `live_height`, rewind, and the
differential oracle need no changes. (If any `match` on `Region` is
exhaustive, add the arm.) The `region_rank` helper in view tests needs a
`Palette` rank between `Live` and `InputChrome`.

### 4. `mod.rs` — `Renderer::set_theme`

```rust
pub fn set_theme(&mut self, theme: Theme) { self.theme = theme; }
```

Next `draw` re-renders the live region in the new colors; cemented scrollback
keeps the old colors (immutable history — intended).

### 5. `main.rs` — key routing + effect handling + persistence

Key arms run **before** the plain-char insertion arm, in this order:

1. Palette open + `Up`/`Down` → `screen.palette_up()/down()`, `needs_draw`.
2. Palette open + `Esc` → `screen.palette_dismiss()`, `needs_draw`.
3. Palette open + `Tab` → replace `screen.input` with `/{name} ` (trailing
   space; for arg-taking commands later), close palette, `needs_draw`.
4. `Enter` → `if let Some(effect) = screen.execute_selected_or_input()`:
   clear input, close palette, apply:
   - `SetLayout(l)` → `screen.apply_effect(..)` + `persist_ui_config`;
   - `SetTheme(name)` → resolve the name through the shared theme catalog and
     apply the loaded palette; unknown names are rejected rather than mapped
     to a different palette. Update a local `theme_name: String` (initialized
     from `cli_config.theme.name`), persist.
   `needs_draw = true`. Else: existing submit path, unchanged.
5. Plain `Char(c)`/`Backspace` — unchanged (they call `push_char`/`pop_char`,
   which now also refresh the palette).

Persistence: extend `CliConfig::persist_ui(path, mode, layout)` with a `theme`
parameter (update the two existing call sites + tests); `persist_ui_config`
takes the current theme name. `pluto.toml` gains `theme = "dark"` under the
existing theme table — check how `ThemeConfig` is serialized first and reuse
that table rather than inventing a parallel key.

### 6. Tests

- `model.rs` unit tests: palette opens on `/`, filters by prefix
  (`/theme d` → only `theme dark`), wraps on up/down, clamps `selected` when
  the filter shrinks, dismisses, `execute_selected_or_input` precedence
  (palette selection beats raw text; non-command input → `None`).
- `view.rs` goldens: one snapshot with the palette open (bare `/`, all four
  commands, first selected, reversed row) in both layouts; one with a typed
  filter (`/theme d`); width 20 (truncation) + 80.
- proptest (`test_utils`): add `Step::PaletteUp/PaletteDown` (cheap; drives
  the reducers through the invariant suite — the palette is live-region
  content, so (b)/(d) cover it immediately). Do NOT add palette opens to the
  strategy via random chars alone — `Push('/')` already covers that; assert
  nothing new, just let existing invariants eat it.
- `main.rs` has no test harness for key routing; keep the routing thin and
  the logic in `Screen` (which is tested) — do not add a harness in this PR.

## Acceptance

- `cargo test -p pluto-cli` green, `PROPTEST_CASES=1024` green, clippy clean
  in changed files, `cargo fmt`.
- Goldens reviewed (`cargo insta review`) and committed.
- No changes to the repaint protocol; no new dependencies; no mouse event
  handling anywhere.
- `/theme dark` and `/layout zen` work end-to-end via mock playback, and
  `pluto.toml` round-trips all three of theme/mode/layout.

## Pitfalls

- **Caret**: do not touch `derive_caret` — it already counts palette rows
  correctly because `rows_up` is derived from line positions. If you find
  yourself adding palette arithmetic, stop.
- **Palette state drift**: `selected` must be clamped whenever the candidate
  list shrinks (typed filter narrows). All clamping lives in
  `refresh_palette`, never in key handlers.
- **No double execution**: `Enter` must not both execute the command and
  submit the raw `/theme dark` text to the agent — the effect path returns
  early, before db persist and `runner.prompt` (same rule as `/expand`).
- **Truncation, not wrap**: a wrapped palette row breaks the
  one-row-per-candidate contract and desyncs `selected` from what's visible.
- **Theme name stringly-typed at the boundary**: the catalog is the single
  name-resolution boundary; unknown names return a typed error rather than
  selecting an unrelated fallback palette.
