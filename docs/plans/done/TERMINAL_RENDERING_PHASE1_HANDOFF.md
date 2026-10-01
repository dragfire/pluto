# Terminal rendering Phase 1 handoff

## Status — 2026-09-29

Phase 1 is **complete**. The recovered final-source workspace run, final-source
scoped checks, both heavy sweeps, focused tmux conformance matrix and mutation
checks passed. Nothing from this increment is committed or pushed.

- Worktree: `/Users/devajitasem/dev/worktrees/pluto-polish_round_1`
- Branch: `wip/transcript-preservation-property`
- HEAD: `2554786 fix(rendering): preserve transcript placement across overlays`
- Scope: Phase 1 of `TERMINAL_RENDERING_CONFIDENCE.md`, including the model and
  production defects its conformance tests exposed. Do not restart the previous
  preservation/accounting redesign.
- User preference: the lead plans and reviews; all edits are performed by a
  Luna-at-max subagent.

Read root `AGENTS.md`, `pluto-cli/AGENTS.md`, and `pluto-tui/AGENTS.md` before
continuing. Preserve the uncommitted work. Do not bypass verification hooks or
commit/push without user authorization.

## Uncommitted implementation

| File | Change |
| --- | --- |
| `pluto-cli/tests/support/mod.rs` | Structured tmux capture, isolated socket/configuration, exact history counts, cursor metadata, one-shot byte delivery and parsed OSC completion marker |
| `pluto-cli/tests/tmux_terminal_conformance.rs` | 98 command/context measurements, clear/text/persistent-state controls, and actual driver-to-tmux regressions |
| `pluto-tui/src/term.rs` | Measured erase, used-row, margin and cursor behavior in `VirtualTerminal` |
| `pluto-tui/src/driver.rs` | Valid physical scrolling for a one-row logical transcript band |
| `pluto-cli/src/ui/profile.rs` | Command counter and a narrow-band workload measuring the workaround's cost |
| `docs/plans/TERMINAL_RENDERING_CONFIDENCE.md` | Findings, Phase 1 verification and the remaining Phase 6 work |

This handoff is an additional documentation file. There were no other dirty or
untracked files when it was written. The implementation source was frozen before
the final workspace run; later edits were documentation only.

## What changed and why

### A terminal-backed conformance gate

The same semantic commands and structured writes go to `VirtualTerminal` and
the production `CrosstermBackend`. Its encoded bytes are delivered to a bare tmux
pane without shell prompts or input echo.

- A unique OSC 2 title marker follows the payload. Capture starts only after
  tmux reports that title, establishing that the parser reached the marker.
- Each probe accepts one feed. `respawn-pane` resets text, cursor and visibility;
  repeated feeds would not be a continuous sequence. A test pins rejection of a
  second feed without resetting the existing state.
- Capture uses `capture-pane -N`, strict UTF-8 and display-width padding. It does
  not strip meaningful whitespace or join physical rows.
- Empty history is handled separately. Captured history length must equal
  `history_size`. Text/order, cursor coordinates and visibility are compared.
- Diagnostics include tmux version, geometry, history limit, locale and relevant
  configuration. Current support uses an isolated `-S` socket in a temporary
  directory; consult source rather than earlier reports about `-L`.
- The matrix covers 14 command/clear-mode effects at seven cursor contexts.
  Additional cases cover Unicode, final-column writes, persistent margins,
  erase/rewrite, empty and explicitly blank history, and completion-marker state.

Only tmux 3.6b has been measured here. This is a scoped geometry contract, not a
general VT suite. Styling and synchronized presentation timing are not certified.

### The model now follows the measured terminal

1. Whole-display erase at home banks the prefix through the last used row, not
   zero rows or the entire pane unconditionally. Explicitly written spaces and
   interior blank rows count; untouched trailing rows do not.
2. `screen_written` follows writes, scrolling and clip/pad resizing. Full-line
   and full-tail erases clear the relevant flags. Partial erases preserve the
   used prefix, including a blank prefix. This last distinction was measured,
   not inferred from visible text.
3. Equal DECSTBM bounds are ignored. A requested one-row region therefore leaves
   the previous margins in force; a newline at the physical bottom can still
   scroll the full screen.
4. `MoveUp` clamps at the top margin when the cursor is inside the active region.

The erased-row fix was necessary after the first implementation: writing `X` on
row 3, clearing that line, moving home and clearing the display banks **zero**
rows in an 8×4 tmux pane. Retaining the row flag incorrectly banked four blanks.
`erased_tail_rows_do_not_reenter_history_on_a_later_display_clear` and focused
model tests now guard this, including partial-erasure controls.

### A real one-row-band transcript-loss defect

The independent reproduction used the actual driver and encoder in an 8×4 pane:

- Render cement `[c01]` with live rows `[a, b, c]`.
- Append `c02` with the same live rows.
- Expected history: `[c01]`; screen: `[c02, a, b, c]`.
- Before the fix, tmux had history `[]`, screen `[c01, a, b, c]`: `c02` was lost.

The driver issued a one-row scroll region that tmux ignored. The fix borrows the
second physical row when the logical band is one row and the pane permits it.
It scrolls at the physical bottom, clears/writes the logical row, and repaints
the borrowed volatile row in the same transaction. Accounting and reconstruction
policy remain unchanged.

Five sites were audited: append, live-growth shrink repair, shell coverage,
shell eviction during restoration, and overlay repaint lift. The full-viewport
banking helper already uses the physical pane height. Eight real-driver fixtures
cover these paths, batched append, reconstruction, and pane heights one and two.
They assert literal history/screen expectations against both model and tmux.

`profile_narrow_band_append_workload(4)` measures 108 commands, 112 payload bytes,
four scrolls and four banked rows. The added command counter includes cursor
moves and erases; the existing payload metric retains its previous meaning.

## Verification evidence

### Confirmed on the final implementation

`cargo test --workspace` returned **exit code 0**. The lead recovered the explicit
completion result after the agent/approval quota interruption. The local log is
`/private/tmp/pluto-phase1-workspace.log`; it is diagnostic convenience, not a
required handoff artifact.

That run included:

- CLI library: 752 passed.
- TUI library: 166 passed.
- Preservation specification: 61 passed, including the default generated run.
- tmux conformance: 14 passed, including the 98-case command/context matrix.
- All five tmux targets and mock/process integration targets passed.
- Engine library: 602 passed, two existing diagnostic tests ignored.

`git diff --check` is clean after the status reconciliation.

### Final-source scoped and heavy gates

- `cargo fmt --check` passed.
- `cargo check -p pluto-tui --all-targets`,
  `cargo clippy -p pluto-tui --all-targets -- -D warnings`, and
  `cargo test -p pluto-tui --all-features --all-targets` passed with 166 unit
  tests, 61 preservation tests and one example.
- `cargo check -p pluto-cli --all-targets --features bench` and
  `cargo clippy -p pluto-cli --all-targets --features bench -- -D warnings`
  passed.
- `PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants` passed all
  five tests, including the four oracle controls.
- `PROPTEST_CASES=60000 cargo test -p pluto-tui --test transcript_preservation generated_sequences_preserve_the_transcript -- --exact`
  passed exactly one test; 60 were filtered out.
- `rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src`
  returned no matches, and `git diff --check` passed.

### Mutation evidence reported by the implementation agents

Each mutation was applied separately and restored before final verification:

| Mutation | Failure observed |
| --- | --- |
| Restore blank-only `ClearVisible` | Expected banked prefix missing |
| Change used-prefix `last + 1` to `last` | Explicit blank-tail row omitted |
| Restore ignored one-row physical scroll region | Unit and real-tmux history assertions failed |
| Skip the second reconstruction scroll (`index > 0` to `index > 1`) | `c01` missing |
| Change borrowing boundary from pane height `> 1` to `> 2` | Two-row-pane fixture failed |
| Keep used-row flags after full erasure | Both focused erased-row guards failed |

## Remaining scope

Phase 1 has no pending verification. The rest of the rendering plan has since
completed, Phase 6 as an investigation rather than an adapter. The separate
`done/RENDER_COORDINATION_STATE_MACHINE.md` is also complete; do not conflate
the plans' phase numbers.
