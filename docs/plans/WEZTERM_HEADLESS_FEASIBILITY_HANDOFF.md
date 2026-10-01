# WezTerm headless feasibility — handoff

## Status

**Open; experiment not started (2026-10-01).** All phases in both rendering
plans are complete. WezTerm was deliberately deferred as open and untried; this
bounded investigation does not reopen the archived phases.
Implementation belongs to a **Luna subagent at max reasoning**; the lead agent
owns planning, evidence review, and acceptance.

## Objective and scope

Determine whether an isolated, headless WezTerm mux server can supply reliable
terminal observations, including across a resize. If it can, measure the two
terminal behaviors on which Pluto's cement rendering depends. A working full
WezTerm integration suite is a possible follow-up, not this task's deliverable.

Proposed timebox for this investigation: one half-day. Stop at a reproducible
capability blocker or after the feasibility checks and foundational probes are
complete.
If the session ends with an unresolved question, record it as unverified,
including the next concrete experiment; do not turn an incomplete search into
a claim that automation is impossible.

If isolated startup, exact-size observation, or an A → B → A resize cannot be
shown within the timebox, stop before comparing terminal behavior or proposing
an adapter. Record the blocker and the next concrete experiment.

Do not remove `Coverage.top`, refactor the rendering lifecycle, change renderer
policy, install a new default terminal, or alter the developer's terminal
configuration as part of this experiment.

## Starting point

- `a97fac3` completed the coordination plan's blocked-lifecycle tests and
  profiling work.
- `4feac61` corrected the second-emulator conclusion and the placement-test
  rationale. Review accepted both corrections; only comments and docs changed.
- tmux 3.6b is the only emulator measured by the existing gates.
  `VirtualTerminal` models those observations, not universal terminal policy.
- The earlier investigation inspected WezTerm's CLI and incorrectly treated
  missing cursor data there as a limitation of the whole product. The Lua mux
  API exposes cursor, dimensions, and text access. The end-to-end headless
  capture and resize path remains untested here.
- The prior review passed `cargo test --workspace`, all 21 renderer tests, and
  `cargo fmt --check` before the documentation correction. These are historical
  results, not validation of this experiment or a later checkout.

## Read first

- [Repository instructions](../../AGENTS.md),
  [CLI instructions](../../pluto-cli/AGENTS.md), and
  [TUI instructions](../../pluto-tui/AGENTS.md).
- [Rendering confidence plan](done/TERMINAL_RENDERING_CONFIDENCE.md), especially
  the measured scroll/erase behavior and Phase 6's dated correction.
- [Coordination plan](done/RENDER_COORDINATION_STATE_MACHINE.md), particularly
  the Phase 4 finding about the saved anchor; that cleanup stays separate.
- [Terminal support](../../pluto-cli/tests/support/mod.rs):
  [`TmuxAppState`](../../pluto-cli/tests/support/mod.rs#L292),
  [`TmuxProbe`](../../pluto-cli/tests/support/mod.rs#L755),
  [`TmuxPaneState`](../../pluto-cli/tests/support/mod.rs#L768), and probe
  [`diagnostics`](../../pluto-cli/tests/support/mod.rs#L971),
  [`feed`](../../pluto-cli/tests/support/mod.rs#L982), and
  [`state`](../../pluto-cli/tests/support/mod.rs#L1022).
- [Conformance probes](../../pluto-cli/tests/tmux_terminal_conformance.rs):
  `Sequence`, `encode`, `measure`, and the tests named below.
- [Production encoder](../../pluto-tui/src/backend.rs) and
  [terminal model](../../pluto-tui/src/term.rs).

Verify the selected version's signatures and semantics in primary docs/source
before writing calls. Start with [mux-startup](https://wezterm.org/config/lua/mux-events/mux-startup.html),
[cursor access](https://wezterm.org/config/lua/pane/get_cursor_position.html),
[dimensions](https://wezterm.org/config/lua/pane/get_dimensions.html), and
[MuxPane source](https://github.com/wezterm/wezterm/blob/main/lua-api-crates/mux/src/pane.rs).
Inspect the scripting APIs for creation and resize as well as the CLI.
Record the actual binary version and source revision consulted; `main` moves.

## Boundary and failure behavior

The stable observation is ordered physical history rows, ordered visible rows,
pane width/height, cursor coordinates, and cursor visibility. Preserve blank
rows and the exact history/screen boundary. Record history capacity and any
truncation so lost data cannot be mistaken for successful preservation.

Keep WezTerm process control, Lua values, row indices, and serialization private
to the experiment's adapter. Compare observations through a small neutral data
shape; do not deserialize WezTerm data into a type named `TmuxAppState`. Reuse
the production byte encoder and probe cases where practical without a broad
test-harness refactor. No runtime registry or production extension point is
needed for this experiment.

Distinguish startup/configuration failures, unsupported operations, geometry
mismatches, synchronization timeouts, incomplete captures, and actual emulator
behavior differences. Include commands, stderr, and the last valid snapshot in
failures. Missing data must not become an empty history or a default cursor.

## Execution sequence

1. **Establish an isolated headless process.** Use a dedicated temporary config,
   socket, and state directory. Record OS, binary version, locale, configuration,
   and exact launch command. Launch `wezterm-mux-server` without attaching a GUI;
   verify that the chosen Lua startup/control path executes. Clean up only
   processes and files owned by the experiment, including on failure.

2. **Prove observation fidelity at an exact size.** Start a pane at a chosen
   width and height, and read back those dimensions. Feed distinctive numbered
   rows through a controlled producer with no prompt or input echo. Capture
   history separately from the screen, plus cursor position and visibility.
   Exercise nonempty history, blank interior/trailing rows, and a hidden cursor.
   Inspect whether the text API trims rows or returns logical rather than
   physical lines; do not conceal such losses by trimming both observations.
   Check readiness with a bounded observable handshake whose instrumentation
   does not change the state being measured. Repeated captures must agree.

3. **Prove A → B → A resize.** Use explicit sizes such as 40×10 → 32×7 → 40×10,
   confirm the observed dimensions at each step, and retain every snapshot.
   Include content long enough to wrap and enough output to bank history.
   Add a height-only cycle to distinguish rewrapping from row movement.
   Returning to A does not by itself imply identical history: record the
   emulator's actual reflow behavior and check for missing/duplicated markers.

4. **Measure the foundational behaviors if steps 1–3 pass.** Feed identical
   production-encoded bytes to fresh tmux and WezTerm panes for each case:
   - Scroll a region ending at the pane bottom, with both zero and nonzero
     region tops. Start from
     [`a_region_ending_at_the_pane_bottom_moves_its_top_row_into_history`](../../pluto-cli/tests/tmux_terminal_conformance.rs#L346)
     and
     [`a_region_starting_below_row_zero_still_banks_the_row_that_leaves_it`](../../pluto-cli/tests/tmux_terminal_conformance.rs#L388).
   - Erase from the home cell and inspect native history as well as the screen.
     Start from
     [`display_erases_match_tmux_for_empty_partial_full_and_blank_tail_screens`](../../pluto-cli/tests/tmux_terminal_conformance.rs#L477),
     preserving its distinction between display-clear modes and screen shapes.
   Compare complete observations. A difference from tmux is a measurement,
   not permission to normalize the difference away or change `VirtualTerminal`.

## Deliverables and acceptance

Retain a reproducible script or small harness, its isolated configuration, exact
byte sequences, raw captures, and a short results table. Record artifact paths,
commands, versions, geometry, history/screen split, cursor, and synchronization
method so another session can reproduce each conclusion.

Report one of these outcomes:

| Outcome | Required evidence | Next action |
| --- | --- | --- |
| Feasible, foundational behavior agrees | Reliable capture and resize plus matching probe observations | Propose a small second-emulator adapter and selected rendering contracts |
| Feasible, behavior differs | Same reproducibility plus exact first divergence and byte sequence | Review renderer portability implications before implementation changes |
| Blocked or incomplete | Reproducer, observed failure, APIs examined, and unresolved capability | State the specific blocker or next experiment; make no global impossibility claim |

The lead reviews observation fidelity before accepting behavior comparisons.
Missing cursor visibility, discarded blank rows, or an inferred history split
means the observation contract has not passed, even if text looks correct.

For documentation-only work, inspect the diff and links; report that runtime
gates were not rerun. If Rust/test support changes, run the relevant crate gates
from the scoped instructions plus `cargo test --workspace` and
`cargo fmt --check`. Changes to shared tmux support require its affected terminal
targets. Any new integration target must be classified by the xtask gate.
New bug regression tests must satisfy the repository's mutation requirements.

No profiler change is expected for an isolated external probe: it adds no Pluto
interaction or rendering hot path. Reassess that statement if scope changes.

Update this document with measured results and explicit remaining work. Once
the bounded investigation is complete, archive it under `done/` and fix relative
links. Keep the two completed rendering plans archived; add a result reference
there only when there is new evidence to report.
