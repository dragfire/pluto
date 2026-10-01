# Agent Instructions — pluto-tui

Scoped rules for this crate. The repo-wide rules in ../AGENTS.md still apply,
and the full UI test gate lives in ../pluto-cli/AGENTS.md because the two
crates are gated together.

## Test gate
- Green before merge: `cargo test -p pluto-tui --all-features --all-targets`
- `--all-targets` is required because it runs `examples/todo.rs`, the
  application-independent acceptance test for the `pluto-tui` framework.
- `--all-features` is required because `markdown` is default-off; without it,
  its 19 tests do not compile.
- `cargo check -p pluto-tui --all-targets` must compile, and
  `cargo clippy -p pluto-tui --all-targets -- -D warnings` must be clean.

## Framework boundary
- Keep Pluto application types and render-policy fields out of the framework:
  `rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src`
  must produce no matches. This boundary check catches application coupling
  that can compile and pass rendering tests unnoticed.
- `theme::tests::studio_role_lists_cover_every_shipped_role` passes under
  `-p pluto-tui` and fails under `--workspace`. See "Feature unification" in
  ../AGENTS.md — the workspace build is what ships.

## Single-emulator limit

`VirtualTerminal` is a cache of tmux's behaviour. tmux 3.6b is the only
terminal any gate here has measured. That is a statement about what has been
tested, not about what can be: one candidate is open and untried, below.

- Do not assert in a comment, a doc, or a test name that a behaviour is what
  "terminals" do. Say tmux, and name the measurement in
  `pluto-cli/tests/tmux_terminal_conformance.rs`. Scrollback-on-erase in
  particular is emulator policy, not ECMA-48: every candidate library disagreed
  with tmux about it, so there is no specification to be correct against.
- Do not adopt a terminal crate as a second oracle. `vt100` 0.16.2 and
  `alacritty_terminal` 0.26.0 were both checked against the two behaviours the
  cement design rests on, and both get the scroll-region rule wrong. The table
  is in `docs/plans/done/TERMINAL_RENDERING_CONFIDENCE.md`.
- A second-emulator candidate qualifies only if it runs with no display, reads
  ordered scrollback separately from the visible grid, and reports the cursor.
  Ruled out on those terms: Ghostty 1.3.1 exposes no action that reads a
  pane's text; Alacritty 0.16.1's IPC is window and config only; kitty's
  remote control reads scrollback and cursor but needs OpenGL 3.3.
- **WezTerm is open and untried.** Its `wezterm cli` surface does not report
  the cursor, and a 2026-09-30 investigation stopped there and wrongly
  concluded no candidate existed. The Lua mux API supplies every field
  `TmuxAppState` carries: `pane:get_dimensions()` gives `cols`,
  `viewport_rows`, `scrollback_rows`, `physical_top` and `scrollback_top`
  (the history/screen split), `pane:get_cursor_position()` gives `x`, `y`,
  `shape` and `visibility`, and `get_lines_as_text` gives ordered rows.
  Whether `mux-startup` fires under `wezterm-mux-server`, and whether a pane
  can be given an exact geometry and resized there, are the open questions.
  Check a vendor's scripting API before concluding its CLI is all it has.
- To check a GUI emulator by hand at release time, capture the byte stream with
  `script(1)` and replay it with `cat`. That is a manual check, not a gate, and
  it verifies the two behaviours in the plan's table: whether a row leaving a
  `DECSTBM` region reaches scrollback for both zero and non-zero region tops,
  and what `CSI J` at the home cell does to scrollback.
