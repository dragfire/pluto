# WezTerm measurements of production driver contracts

## Status

**Complete (2026-10-01).** Follow-up to the completed
[headless feasibility investigation](WEZTERM_HEADLESS_FEASIBILITY_HANDOFF.md).
The selected driver contracts agree in tmux and the pinned headless WezTerm.
Implementation ran with Luna at max reasoning; the lead independently reproduced
all checkpoints, reviewed cleanup, and verified the guards with mutations.
This document records completed experiment work and its original acceptance scope,
not a future renderer implementation plan.

## Measured results

WezTerm `20240203-110809-5046fc22` and tmux 3.6b agree at all **47 checkpoints
across 13 scenarios**. The eight narrow-band controls, in-place cursor update,
complete and bounded replay followed by ordinary append, and both native
resize/caller-replay cycles have zero contract violations. These ASCII fixtures
retain every owed cement/shell row in order, show the expected live rows, and
restore the requested cursor. This bounded result does not establish a universal
terminal policy or undo the nine foundational history differences.

| Selected cases | Checkpoints | Result |
| --- | ---: | --- |
| Eight existing narrow-band fixtures | 24 | Equal; fixed final history/screen controls pass |
| Cursor-bearing frame and in-place live update | 3 | Equal; cursor changes from `(2,1)` to `(3,1)` |
| Complete replay followed by append | 4 | Equal; transcript retained without duplicates |
| Bounded replay followed by full canonical append | 4 | Equal; omitted prefix stays omitted |
| Width/height cycle and height-only control | 12 | Equal before native resize, after resize, and after caller replay |

The bounded fixture starts with canonical `c01`–`c09`, replays
`c01,c07,c08,c09` with canonical watermark `(9,1)`, and then renders full
canonical `c01`–`c10` against the previous canonical frame. The terminal retains
`c01,c07,c08,c09,c10`; `c02`–`c06` do not reappear. Both replay scopes report
`Reconstructed`, and the subsequent ordinary render reports `Drawn`.

Both resize scenarios begin at 40×10 with 12 short cement rows and two live
rows. The width/height case visits 32×7; the control visits 40×7. History counts
are `4 → 7 → 7 → 4 → 4` for initial render, native shrink, caller replay,
native grow, and caller replay. The visible requested cursor follows
`(2,9) → (2,6) → (2,6) → (2,9) → (2,9)`. These frames contain short prewrapped
ASCII rows; width-dependent application compilation and Unicode are not covered.
The earlier feasibility resize separately measures long wrapped ASCII output.
The completed [application wrapping gate](WEZTERM_APPLICATION_WRAP_GATE.md)
adds real reducer/coordinator compilation, multiline input, and eleven finite
glyph-width probes, with a separate opt-in xtask command.

The implementation run and lead reproduction use fresh private servers and the
same production `FrameDriver` lifecycle within each scenario. Exact driver
deltas and neutral observations reproduce at all 47 checkpoints. Each checkpoint
retains three agreeing tmux RPC captures and three distinct WezTerm capture
generations, raw physical rows, geometry, capacity/truncation state, CLI/Lua
cursor cross-checks, title readiness markers, and cleanup receipts.

Evidence:

- [Implementation run](../../../scripts/experiments/wezterm-headless/artifacts/driver-sequences/20261001T192028Z-16762-b1308f7c/run.json).
- [Independent fixed-control review](../../../scripts/experiments/wezterm-headless/artifacts/driver-final-reproduction/20261001T192032Z-17345-68d61ed5/lead-review.json) and [exact reproduction](../../../scripts/experiments/wezterm-headless/artifacts/driver-final-reproduction/20261001T192032Z-17345-68d61ed5/independent-reproduction.json).
- [Foundation recheck](../../../scripts/experiments/wezterm-headless/artifacts/driver-foundation-recheck/comparison-20261001T191045Z-88565-abaf88fa/comparison-results.json): all 12 cases reproduce the original three equal/nine history-different result.
- [Source-derived guard mutation](../../../scripts/experiments/wezterm-headless/artifacts/driver-validation-mutations/one-row-delta-slice-20261001T191427Z/validation.json).

The mutation changes the exporter slice from newly emitted bytes to the full
accumulated prefix in the one-row fixture. It drives the actual exporter and
persistent terminals: both history sequences become
`c01,c01,c02,c03,c04`, and the independent reviewer exits 1. Terminal agreement
alone still passes, demonstrating why independent retention obligations matter.
The live exporter was unchanged. Applying that mutation to the batch fixture
first survived: the repeated initial delta overwrites an unbanked visible row
and is observationally idempotent. Its receipt is preserved rather than claimed
as a successful guard.

Setup failures are retained separately from terminal results. The first expanded
run rejected an unsupported tmux `new-window -x` flag; the installed primary
manual guided the correction. A foundation build raced an incomplete enum edit;
the helper now builds its named binary. Clean subsequent runs supersede those
failures. Earlier one-case prototypes also retain their history-limit/setup
failures and accepted batch checkpoint evidence.

No selected sequence establishes a user-visible WezTerm failure requiring a
renderer change. Keep the normal tmux gates and the renderer policy as they are.
The reusable observation/capture helpers and the persistent private adapter stay
in the standalone experiment; there is no new production dependency, runtime
selection, or integration-test target. Broader content, lifecycle, and terminal
release coverage would be a separate decision.

## Validation and limits

The final independent run passes all 13 cases and 47 checkpoints, with every
owned pane explicitly closed (one per ordinary case, three per resize case).
All 26 implementation/lead cleanup receipts report successful commands and
private-root removal. A real stderr-log open failure after stdout opens also
removes partial startup state; changing the copied constructor exception branch
makes the cleanup guard fail. Evidence is in
`scripts/experiments/wezterm-headless/artifacts/driver-validation-gates/constructor-failure/validation.json`.

`cargo test --workspace` passed 1,770 tests with two ignored; the retained log is
`scripts/experiments/wezterm-headless/artifacts/driver-validation-gates/cargo-test-workspace.log`.
Workspace and standalone Rust formatting, the helper's offline build, Python
syntax, documentation links, and whitespace checks pass. No production crate
source or shared normal terminal-test support changed, so their scoped terminal,
profiling, and benchmark gates were not rerun. The experiment is outside the
workspace and adds no normal integration-test target.

The parser and these contracts cover ASCII physical rows. Unicode, cell styles,
width-dependent application recompilation, whole-tab resize, other OS/releases,
and unselected renderer/application lifecycles remain unverified. The nine
foundation differences still limit tmux-derived policy claims. No production
renderer change is justified by the selected passing sequences alone.

## Original boundary and failure behavior

Production `FrameDriver` and `CrosstermBackend` emit bytes through their public
interfaces. The experiment sends the same bytes to independent tmux and WezTerm
panes and observes each transition. Ordered physical history rows, visible rows,
geometry, and cursor coordinates/visibility are the neutral contract. Vendor
process control, Lua values, stable row indices, capture serialization, and resize
commands stay private to test-only adapters.

There is no production configuration registry or runtime extension point. Extract
shared experiment support only where existing and new probes actually consume it.
Preserve the existing twelve foundational probes and their evidence.

Startup, unsupported controls, geometry mismatch, incomplete rows, absent cursor
data, and synchronization timeouts fail explicitly with commands, stderr, and the
last capture retained. Actual terminal differences are successful measurements.
Record native capacity/truncation; padding may supply blank cells within an
observed row, never missing rows or an inferred history split. Use fresh isolated
state and whitelisted environments, with cleanup of owned resources on failure.

## Original selected transitions

- Ordinary append and an in-place live update, including a non-home cursor.
- The eight existing narrow-band driver fixtures: batch append, reconstruction,
  live growth, three shell/overlay transitions, two-row and one-row panes.
- Complete and bounded purge/replay, with the caller's actual emission watermark
  and explicit handling of `FrameOutcome` and `ReflowOutcome`.
- Native resize and caller-owned reconstruction, with a width/height A → B → A
  cycle and a height-only control. Observe before resize, after native resize,
  and after replay. Frames must satisfy the driver's prewrapped-row contract.

Keep a persistent pane and driver lifecycle within each scenario. Capture every
checkpoint, rather than only feeding a concatenated final byte stream. Initial
shell content and cursor must match the driver's declared starting viewport.
The readiness marker must not park or normalize the cursor.

## Source review checkpoint

Pinned WezTerm `term/src/screen.rs::scroll_up` selects history removal when the
region starts below row zero. A row-zero region can retain history even when its
bottom is above the pane bottom. This source finding narrows the hypothesis;
actual driver captures remain the acceptance evidence. The source is at
[`5046fc225992db6ba2ef8812743fadfdfe4b184a`](https://github.com/wezterm/wezterm/blob/5046fc225992db6ba2ef8812743fadfdfe4b184a/term/src/screen.rs).

The current driver's partial-region append and shrink paths all start at row
zero. Its direct banking helper uses a fullscreen region. The previously
measured nonzero-top and display-erase differences therefore do not alone
establish a driver contract violation.

## Fixture obligations

The original tmux tests give these final-state controls. The new harness must
also observe each preceding checkpoint. Physical equality and contract retention
are separate results; covered transcript rows are not required to be visible
until the overlay closes.

| Existing fixture | History owed at final state | Visible rows |
| --- | --- | --- |
| Batch append | `c01`, `c02`, `c03` | `c04`, `v0`, `v1`, `v2` |
| Reconstruction | `c01`, `c02`, `c03` | `c04`, `v0`, `v1`, `v2` |
| Live growth | `c01` | `v0`, `v1`, `v2`, `v3` |
| Overlay covers shell | `shell` | `v0`, `v1`, `v2`, `v3` |
| Overlay append lifts shell | `shell` | `c01`, `v0`, `v1`, `v2` |
| Overlay close evicts shell | `shell` | `c01`, `v0`, `v1`, `v2` |
| Two-row pane | `c01`, `c02`, `c03` | `c04`, `v0` |
| One-row pane | `c01`, `c02`, `c03`, `c04` | `v0` |

A missing row in both native history and the visible screen is loss at the
terminal boundary. It does not by itself establish loss from Pluto's canonical
application state. After explicit replay, only the caller's selected retained
transcript should remain; a subsequent append must preserve it without duplicate
rows. A native resize checkpoint records emulator reflow rather than asserting
that its physical rows are invariant.

## Original acceptance and remaining decisions

Retain reproducible scripts, exact per-transition bytes, source/config snapshots,
raw repeated captures, neutral observations, capacities, cleanup, and the first
divergence. Distinguish physical differences from loss, duplication, live-row
fidelity, or cursor violations of the selected driver contracts. Independently
reproduce the measured cases and validate fixture guards at the real entry point,
including a mutation drawn from implementation bounds, operators, or indices.

If a user-visible failure is established, document the minimal sequence and
propose portability changes with trade-offs. The measurements alone do not
authorize a renderer policy rewrite or a lifecycle refactor.

Run the standalone exporter build, its Rust formatting, script syntax, retained
foundational probes if their adapter changes, `cargo fmt --check`, and
`cargo test --workspace`. Crate source or shared test-support changes additionally
require their scoped gates and classification of any new integration target.
No profiler change is expected for external measurement code: it adds no
interactive production path. Reassess if scope changes.

Update this document with measured results and archive it under `done/` when the
selected investigation is complete. Unicode and broad terminal compatibility
remain outside the verified ASCII capture vocabulary.
