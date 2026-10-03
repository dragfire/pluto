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
- Run the workspace build too: `-p pluto-tui` and `--workspace` compile
  `serde_json` differently. See "Feature unification" in ../AGENTS.md — the
  workspace build is what ships. (`theme::tests::studio_role_lists_cover_every_shipped_role`
  used to fail under `--workspace` and now sorts explicitly; it passes under both.)

## Single-emulator limit

`VirtualTerminal` is a cache of tmux's behaviour. tmux 3.6b is the only
terminal in the normal gates. A separate headless WezTerm experiment is
recorded below; it does not make the model universal terminal policy.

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
- **WezTerm headless observation is feasible at the measured release.** The
  isolated experiment uses `20240203-110809-5046fc22`: `mux-startup` creates
  exact-size panes, Lua escape captures preserve physical blank rows and the
  history/screen split, and split-pane CLI adjustments support A → B → A
  resize. `get_lines_as_text` trims positional blanks and is not a fidelity
  capture. This binary's CLI JSON also reports cursor coordinates and
  visibility; the earlier claim that it did not was incorrect. The adapter
  remains experimental and its parser covers ASCII plus the finite UI glyphs
  verified by direct native cursor probes. Native
  history differs from tmux for nonzero-top bottom-ending scrolls and the
  measured nonempty display erases. See
  `docs/plans/done/WEZTERM_HEADLESS_FEASIBILITY_HANDOFF.md` for receipts and limits.
  Check the selected binary and scripting API before ruling out a capability.
- Selected production driver sequences also agree in that pinned WezTerm and
  tmux: 13 ASCII scenarios and 47 captured checkpoints cover narrow bands,
  shell overlays, cursor updates, complete/bounded replay followed by append,
  and native resize with caller replay. This is bounded experimental evidence,
  not an expansion of the normal terminal gates. See
  `docs/plans/done/WEZTERM_DRIVER_CONTRACTS.md` for exact controls and limits.
- `cargo xtask terminal-compare` is a separate opt-in gate with explicit pinned
  binary paths. Its 67 checkpoints include the selected driver sequences and
  a reducer/coordinator wrapping fixture, bounded replay/append, multiline
  caret, and eleven glyph-width probes. A widening preview follows the two
  remaining visible cement rows; its live block ends above a blank bottom row
  until reconstruction. A compiler's relative caret alone does not prove a
  bottom-anchored preview. See
  `docs/plans/done/WEZTERM_APPLICATION_WRAP_GATE.md` for controls and receipts.
- To check a GUI emulator by hand at release time, capture the byte stream with
  `script(1)` and replay it with `cat`. That is a manual check, not a gate, and
  it verifies the two behaviours in the plan's table: whether a row leaving a
  `DECSTBM` region reaches scrollback for both zero and non-zero region tops,
  and what `CSI J` at the home cell does to scrollback.
