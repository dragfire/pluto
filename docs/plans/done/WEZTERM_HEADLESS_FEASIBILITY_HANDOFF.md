# WezTerm headless feasibility — handoff

## Status

**Complete (2026-10-01): feasible, foundational behavior differs.** Headless
startup, exact-size physical observations, and split-pane A → B → A resize
passed at the pinned release. All 12 production-encoded comparisons completed;
three agree and nine differ only in native history. The normal gates and
renderer policy are unchanged. Luna at max reasoning implemented the private
experiment; the lead reviewed fidelity, drove mutations, and reproduced it.

The completed [interruption and resume gate](WEZTERM_INTERRUPTION_RESUME_GATE.md)
extends the opt-in measurements through partial-stream cancellation, active
shutdown, and restoration in a second Pluto process.

## Measured result

Environment: macOS 27.0 arm64, Python 3.14.6, locale `C.UTF-8`, tmux 3.6b,
WezTerm `20240203-110809-5046fc22`. Each case used fresh isolated processes,
config, HOME/XDG state, socket, and controlled producer. The adapter returns
ordered physical history/screen rows, geometry, and cursor coordinates and
visibility. Vendor indices, escape serialization, and control remain private;
there is no production extension point or configuration registry.

| Case | Geometry | tmux history rows | WezTerm history rows | Complete observation |
| --- | --- | ---: | ---: | --- |
| Bottom-ending scroll, top 0 | 40×5 | 1 (`r0`) | 1 (`r0`) | Equal |
| Bottom-ending scroll, top 1 | 40×4 | 1 (`r1`) | 0 | History differs |
| Both display-clear modes, empty | 8×4 | 0 | 0 | Equal (2 cases) |
| Both display-clear modes, partial | 8×4 | 2 | 0 | History differs (2 cases) |
| Both display-clear modes, full | 8×4 | 4 | 0 | History differs (2 cases) |
| Both display-clear modes, blank middle | 8×4 | 3, including interior blank | 0 | History differs (2 cases) |
| Both display-clear modes, explicit blank tail | 8×4 | 4, including blank tail | 0 | History differs (2 cases) |

The modes are production `ClearVisible` (`CSI 2 J` with home positioning) and
`Clear(FromCursorDown)` (`CSI J` at home). Every comparison has equal visible
rows and cursor `(0, 0, visible)`. The first divergent row is history row 0:
`r1` for the nonzero-top scroll, `r0` for each nonempty clear. WezTerm has no
row there. Native capacities were 200 and 10,000 respectively; these fixtures
retained at most four rows, so capacity truncation explains none of the differences.

[Complete comparison results](../../../scripts/experiments/wezterm-headless/artifacts/comparison-20261001T175315Z-31688-fe9259c6/comparison-results.json)
retain the exact production byte hex and first divergence for every case.
The [independent lead run and acceptance review](../../../scripts/experiments/wezterm-headless/artifacts/comparison-20261001T175407Z-34516-54581ca5/lead-review.json)
reproduced all domain rows, geometry, cursor, and production byte hashes exactly.
Each case directory contains the binary stream, separate title-marker bytes,
three raw captures per terminal, full neutral observations, CLI cursor checks,
and cleanup receipts. The title handshake follows the sequence without moving
the cursor. Padding supplies blank cells within captured rows only; no missing
row or history boundary is inferred. WezTerm captures come from three distinct
atomic snapshot generations; tmux captures are three agreeing RPC observations.

[Reproduction commands and adapter limits](../../../scripts/experiments/wezterm-headless/README.md)
cover fidelity, resize, and comparison. [Release pin and checksum](../../../scripts/experiments/wezterm-headless/artifacts/release-pin/release.json)
record the official asset and consulted source commit. The binary remains in a
private temporary directory, with no global install or terminal configuration changes.

## Remaining work

The selected second-emulator suite was completed in the
[driver contract follow-up](WEZTERM_DRIVER_CONTRACTS.md): all 13 scenarios and
47 checkpoints agree, including row-zero regions ending above the pane bottom,
reconstruction, bounded replay followed by canonical append, and resize.
The subsequent [application wrapping gate](WEZTERM_APPLICATION_WRAP_GATE.md)
measures width-dependent reducer/coordinator output and a finite UI glyph
vocabulary, and exposes a separate opt-in xtask check.
The [full-process gate](WEZTERM_PROCESS_GATE.md) subsequently completed selected
keyboard, HTTP streaming, resize-timer, persistence, and process-cleanup checks.
The foundation differences remain measured emulator policy, but do not alone
establish a production defect. Broader driver/application coverage, `Coverage.top`,
and broader application lifecycle coverage remain separate decisions.

The foundational parser covered verified ASCII, SGR, CRLF, and G0 ASCII
designation. Later gates measure finite UI glyph widths; arbitrary Unicode,
cell attributes, whole-tab resize,
and other OS/release combinations remain unverified. Returning to the same
geometry does not promise identical physical history after width reflow.

## Validation

The lead reproduced fidelity and resize, and independently inspected the full
comparison rows, cursor, byte streams, and capture identities. Cursor-hardcoding
and a source-derived subtraction-to-addition mutation failed the real fidelity
entry point. Restoring the wrong height-cycle baseline produced a summary that
failed the raw-checkpoint review:
[height summary validation](../../../scripts/experiments/wezterm-headless/artifacts/lead-height-summary-validation-20261001T174135Z/validation.json).

`cargo test --workspace` passed: 1,770 tests, two ignored, with
[retained output](../../../scripts/experiments/wezterm-headless/artifacts/validation-gates/cargo-test-workspace.log).
The standalone Rust helper builds offline against the actual production backend.
No crate source or shared terminal test support changed; no new integration target
or profiler gate is needed. Final format, script syntax, and link checks are
recorded with the gate receipts.

The sections below retain the original handoff protocol and investigation receipts.

## Investigation checkpoints

- Selected official release: `20240203-110809-5046fc22`, source commit
  `5046fc225992db6ba2ef8812743fadfdfe4b184a`. Both extracted macOS binaries
  report that version; the downloaded ZIP matches the release checksum.
- Isolated [headless startup](../../../scripts/experiments/wezterm-headless/artifacts/initial-startup/startup.json) passed: `mux-startup` wrote its marker, Lua and
  `wezterm cli list --format json` both observed a 40×10 pane, and the empty
  capture contained ten explicit CRLF rows with cursor `(0, 0)`, `Visible`.
  The sandbox initially denied the private socket bind (`Operation not
  permitted (os error 1)`); a narrow escalation allowed the same launch.
- Capture fidelity passed and was independently reproduced by the lead:
  [implementation run](../../../scripts/experiments/wezterm-headless/artifacts/20261001T145456Z-48566-503952b9/observation.json)
  and [lead run](../../../scripts/experiments/wezterm-headless/artifacts/20261001T145636Z-52554-8935884e/observation.json).
  Both retained 200 history rows and ten visible rows, preserved blank rows
  in both, accounted for six oldest rows lost to the configured history cap,
  and reported a hidden cursor at `(7, 3)`. Three distinct captures agreed
  in each fixture stage. Commands, bytes, raw captures, and cleanup receipts
  are beside each observation.
- Lead validation drove the real probe entry point with temporary mutations:
  hardcoding the emitted cursor and changing stable-row subtraction to addition
  both failed the fixture guard. [Receipt and retained source](../../../scripts/experiments/wezterm-headless/artifacts/lead-validation-20261001T145907Z/mutations.json).
- `get_lines_as_text` trims the accumulated text and loses positional blanks;
  it cannot satisfy the observation contract. `get_lines_as_escapes` preserved
  every tested physical row. The parser deliberately accepts only printable ASCII, SGR, CRLF, and
  the verified G0 ASCII designation emitted by this release.
- The first two repeat-capture runs timed out after one or two snapshots.
  Sampling passed after disabling automatic config reload and moving snapshots
  outside the config directory. The exact cause of the earlier stalls has not
  been isolated. Accepted runs needed no CLI wake polling.
- The first comparison attempt completed six cases, then startup failed because
  a case-name-derived Unix socket path exceeded `SUN_LEN`.
  [Failure and stderr](../../../scripts/experiments/wezterm-headless/artifacts/comparison-20261001T175129Z-26813-136fa20f/clear-visible-explicit-blank-tail/wezterm-server.stderr)
  are retained. Short fixed temporary prefixes allowed all 12 cases to pass
  capture and cleanup. This was a harness path-length failure.
- Split-pane resize passed in an 81×21 tab with quiet right/bottom neighbors:
  the target was confirmed at 40×10 before seed output, then captured at
  32×7 and again at 40×10. History counts were 39 → 65 → 38; all 24 markers
  and all 1,800 nonblank ASCII cells survived. The full physical sequence
  lost only its trailing blank row. A subsequent height-only cycle had
  history counts 38 → 41 → 38 and restored its own rows and cursor exactly.
  [Lead reproduction and review](../../../scripts/experiments/wezterm-headless/artifacts/20261001T172949Z-73602-f1e0df98/lead-review.json).
  The original height-only summary compared against the seed state instead
  of its own starting state; the [corrected rerun](../../../scripts/experiments/wezterm-headless/artifacts/20261001T173232Z-80365-58184da7/resize-results.json)
  now compares the correct baseline. Whole-tab
  resize and Unicode capture remain unverified.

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

## Historical starting point

- `a97fac3` completed the coordination plan's blocked-lifecycle tests and
  profiling work.
- `4feac61` corrected the second-emulator conclusion and the placement-test
  rationale. Review accepted both corrections; only comments and docs changed.
- tmux 3.6b is the only emulator measured by the existing gates.
  `VirtualTerminal` models those observations, not universal terminal policy.
- The earlier investigation inspected WezTerm's CLI and incorrectly treated
  missing cursor data there as a limitation of the whole product. The selected
  binary actually reports cursor fields in CLI JSON as well. The Lua mux
  API exposes cursor, dimensions, and text access. The end-to-end headless
  capture and resize path had not been tested at handoff.
- The prior review passed `cargo test --workspace`, all 21 renderer tests, and
  `cargo fmt --check` before the documentation correction. These are historical
  results, not validation of this experiment or a later checkout.

## Read first

- [Repository instructions](../../../AGENTS.md),
  [CLI instructions](../../../pluto-cli/AGENTS.md), and
  [TUI instructions](../../../pluto-tui/AGENTS.md).
- [Rendering confidence plan](TERMINAL_RENDERING_CONFIDENCE.md), especially
  the measured scroll/erase behavior and Phase 6's dated correction.
- [Coordination plan](RENDER_COORDINATION_STATE_MACHINE.md), particularly
  the Phase 4 finding about the saved anchor; that cleanup stays separate.
- [Terminal support](../../../pluto-cli/tests/support/mod.rs):
  [`TmuxAppState`](../../../pluto-cli/tests/support/mod.rs#L292),
  [`TmuxProbe`](../../../pluto-cli/tests/support/mod.rs#L755),
  [`TmuxPaneState`](../../../pluto-cli/tests/support/mod.rs#L768), and probe
  [`diagnostics`](../../../pluto-cli/tests/support/mod.rs#L971),
  [`feed`](../../../pluto-cli/tests/support/mod.rs#L982), and
  [`state`](../../../pluto-cli/tests/support/mod.rs#L1022).
- [Conformance probes](../../../pluto-cli/tests/tmux_terminal_conformance.rs):
  `Sequence`, `encode`, `measure`, and the tests named below.
- [Production encoder](../../../pluto-tui/src/backend.rs) and
  [terminal model](../../../pluto-tui/src/term.rs).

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

## Original execution sequence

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
     [`a_region_ending_at_the_pane_bottom_moves_its_top_row_into_history`](../../../pluto-cli/tests/tmux_terminal_conformance.rs#L346)
     and
     [`a_region_starting_below_row_zero_still_banks_the_row_that_leaves_it`](../../../pluto-cli/tests/tmux_terminal_conformance.rs#L388).
   - Erase from the home cell and inspect native history as well as the screen.
     Start from
     [`display_erases_match_tmux_for_empty_partial_full_and_blank_tail_screens`](../../../pluto-cli/tests/tmux_terminal_conformance.rs#L477),
     preserving its distinction between display-clear modes and screen shapes.
   Compare complete observations. A difference from tmux is a measurement,
   not permission to normalize the difference away or change `VirtualTerminal`.

## Original deliverables and acceptance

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
