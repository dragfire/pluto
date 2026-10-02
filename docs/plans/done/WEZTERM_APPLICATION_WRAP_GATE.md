# Application wrapping and opt-in terminal comparison gate

## Status

**Complete (2026-10-01).**
Follow-up to the [selected driver measurements](WEZTERM_DRIVER_CONTRACTS.md).
This records the original acceptance scope and completed implementation,
not a future renderer implementation plan.

The subsequent [full-process gate](WEZTERM_PROCESS_GATE.md) now covers real
keyboard submission, local HTTP streaming, resize timers, persistence, and exit.
This document's reducer/exporter measurements retain their original scope.

## Measured results

`cargo xtask terminal-compare` passes with tmux 3.6b and WezTerm
`20240203-110809-5046fc22`: **14 scenarios, 67 checkpoints, zero contract
violations, zero terminal differences, and no infrastructure or cleanup
failures**. The original 13 driver scenarios contribute 47 checkpoints; the
application fixture contributes nine UI checkpoints and eleven glyph probes.
The gate remains separate from the normal fast/full/deep tiers and never
downloads binaries.

The application fixture drives real reducer events and the private
`ActiveRenderer` over the production Crossterm encoder. It submits ten turns,
retains a three-line draft, reconstructs with a 24-row tail cap plus the root
header, submits the draft as a new turn, and reopens it. The ordinary append
keeps `ANS07`–`ANS09` and adds `ANS10`; omitted turns do not return.

| UI checkpoint | Columns | Native history rows | Caret `(x,y)` |
| --- | ---: | ---: | --- |
| Initial ordinary update | 40 | 89 | `(18,7)` |
| Bounded replay | 40 | 24 | `(18,7)` |
| Ordinary append after bounded replay | 40 | 35 | `(18,7)` |
| Native narrowing | 32 | 41 | `(18,4)` |
| Narrow preview | 32 | 42 | `(18,6)` |
| Narrow reconstruction | 32 | 25 | `(18,6)` |
| Native widening | 40 | 25 | `(18,6)` |
| Wide preview | 40 | 25 | `(18,6)` |
| Wide reconstruction | 40 | 24 | `(18,7)` |

The first response row is `ANS00 begin long-transcript-word` at 40 columns
and `ANS00 begin` at 32. Complete fixed cement/live lists independently check
continuations, separators, positional blanks, order, and multiplicity before
the shadow frames become terminal obligations. The direct native glyph probes
verify `·↑↓─│╭╮╯╰✨❯`; all occupy one cell except `✨`, which occupies two.
Capture accepts only that finite scalar vocabulary and the observed SGR forms
`0`, `0;1`, `39`, and `38:2::r:g:b` with channels at most 255.

The widening preview is anchored at row 2 because only two transcript rows
remain visible after the narrow reconstruction. `ResizePreview` supplies no
new history; `rows_above` and `live_top` place its seven live rows at 2–8,
leaving row 9 blank and the caret at `(18,6)`. Reconstruction replaces history
and places the live block at row 3. A compiled relative caret does not itself
imply a bottom anchor. This was a correction to the experiment expectation;
production renderer behavior was unchanged.

Native resize checkpoints require geometry only. Preview checkpoints require
their exact anchored live interval, blank tail, and cursor; their native
history is diagnostic. Settled updates/replays require all owed physical rows
and cursor. The measured terminals nevertheless agreed at every checkpoint.

Accepted evidence:

- [Final opt-in gate](../../../scripts/experiments/wezterm-headless/artifacts/application-final-gate/20261001T204956Z-87172-15a89a54/run.json).
- [Independent fixed-content review](../../../scripts/experiments/wezterm-headless/artifacts/application-final-gate/20261001T204956Z-87172-15a89a54/independent-application-review.json).
- [Independent exact byte/observation reproduction](../../../scripts/experiments/wezterm-headless/artifacts/application-final-gate/20261001T204956Z-87172-15a89a54/independent-reproduction.json).
- [Application implementation capture](../../../scripts/experiments/wezterm-headless/artifacts/application-wrap-development/20261001T204349Z-70062-39a5fee7/run.json).
- [Mutation validation](../../../scripts/experiments/wezterm-headless/artifacts/application-final-mutations/validation.json): omitted reconstruction I/O and the source-derived `width.saturating_sub(1)` mutation both fail at `bounded-replay-40` in both terminals. The exporter succeeds, terminal captures complete, and the gate and independent review reject the actual rows. Mutations use isolated source copies; production files were never mutated.
- [Gate rejection checks](../../../scripts/experiments/wezterm-headless/artifacts/application-gate-validation/rejection-checks.json) and [invalid options](../../../scripts/experiments/wezterm-headless/artifacts/application-gate-validation/invalid-options.json).

The full interactive process, resize timer, general Unicode/grapheme behavior,
cell attributes, other releases/platforms, whole-tab resize, and unselected
renderer paths remain outside this fixture. Its synthetic agent events require
no model/provider credentials or network requests. Initial parser, version-pin,
and missing-import failures retain raw captures and cleanup receipts.

## Completed verification

- The [final workspace gate](../../../scripts/experiments/wezterm-headless/artifacts/application-gate-validation/workspace-final.log) passed **1,770 tests**, with three ignored (including the explicit application exporter).
- Scoped CLI tests passed 832 tests; framework all-feature/all-target tests
  passed 229. CLI/framework target checks and clippy, including CLI profiling
  and benchmark targets, passed. The CLI run included mock-model and real-tmux
  process tests. The 1,024-case repaint sweep passed.
- Workspace and standalone-helper formatting, Python syntax, the framework
  coupling check, documentation links, and whitespace checks passed. No new
  `tests/*.rs` integration target was added; the exporter is an ignored library
  test selected exactly by the separate xtask command.
- The [strict-parser foundation recheck](../../../scripts/experiments/wezterm-headless/artifacts/application-final-foundation/comparison-20261001T223003Z-25922-ef6186b4/independent-foundation-review.json)
  preserves all 24 neutral observations from the twelve earlier cases: three
  equal, nine differing only in native history.
- Profiling workloads were inspected. The change adds no production state,
  API, allocation path, or repaint volume; existing resize/bounded-replay
  profiling workloads remain representative and benchmark targets compile.
  [Gate receipts](../../../scripts/experiments/wezterm-headless/artifacts/application-gate-validation/rust-gates.json)
  record the commands and counts.

The first sandboxed CLI run failed six local mock-port tests with
`Operation not permitted`; its retained output is followed by a successful
authorized run. An automatic approval-review usage failure temporarily
prevented the final foundation recheck; it later executed successfully.
The final source and all required gates are clean. Complete capture evidence is
packaged in the [experiment archive](../../../scripts/experiments/wezterm-headless/README.md#reproduction);
extract it to restore the receipt paths linked above.

## Boundary and failure behavior

The application owns reducer events, transcript retention, frame compilation,
resize preview, and reconstruction. Exercise the actual private `ActiveRenderer`
over the production byte encoder through a development exporter; preserve its
encapsulation. Prefer an ignored library-test exporter using the real reducer,
with an explicit output path. A neutral checkpoint carries geometry, driver
bytes, independent history/live/cursor obligations, and replay provenance.

The existing private tmux and WezTerm adapters own processes, sockets, capture
serialization, vendor indices, and native resize commands. Application and gate
selection do not depend on Lua or vendor wire types. The new extension point is
an explicit `cargo xtask terminal-compare` command with supplied binaries; the
normal fast/full/deep tiers remain their existing gates.

Required binaries and their measured versions must be checked. Unknown options,
missing configuration, unsupported capture glyphs/controls, wrong geometry,
incomplete captures, absent cursor data, synchronization timeouts, and failed
cleanup fail explicitly. Gate mode also fails on contract violations or selected
terminal differences; measurement mode can still retain a successful measurement
of differing emulator behavior. A failure retains commands, source/config,
exact emitted bytes, raw captures, and the first divergence.

The previous parser covers ASCII only. Real Pluto UI emits Unicode borders and
prompt glyphs. Extend capture only for verified fixture cell widths without
transliteration or trimming positional blanks; record the supported vocabulary
and reject unverified widths. No broad Unicode fidelity claim follows.

All terminal instances retain fresh whitelisted HOME/XDG state and passive
readiness markers. No credentials, user config, real providers, or global
terminal servers are involved. Explicit paths identify development binaries and
artifact roots, not application configuration.

## Selected coverage

- Populate the transcript through actual reducer/agent events, with long ASCII
  content that wraps differently at 40 and 32 columns.
- Populate multiline input through production key/event routing and verify its
  visible rows and non-home caret.
- Observe the initial frame, native width change, application resize preview,
  and explicit coordinator reconstruction for a 40 → 32 → 40 cycle.
- Exercise bounded application replay followed by a full canonical ordinary
  append, preserving the retained subset without repeating omitted content.
- Preserve the existing 13 driver scenarios, 47 checkpoints, and twelve
  foundational measurements. The foundational history differences are expected
  measurements, not passing renderer parity obligations.

Expected rows must include independent content/order/multiplicity controls;
terminal agreement or a round-trip of the compiler's own output is insufficient.
Native resize observations may legitimately differ before reconstruction;
distinguish them from application contracts rather than rewriting expected rows
to match an emulator. Document the actual boundary exercised: renderer/reducer
export is not a full interactive Pluto process test.

## Verification and completion

Independently reproduce all selected checkpoints. Verify a stale-width or
omitted-reconstruction mutation fails through the real application exporter and
terminal entry point, plus a mutation drawn from source bounds/operators/slices.
Check gate nonzero behavior on invalid options, binary pin mismatch, infrastructure
failure, and contract violations. Restore all mutations and remove owned temporary
resources.

Read and run the scoped CLI/TUI gates for changed crate code, including required
target/clippy checks and the repaint sweep when render/scrollback paths are
touched. Always run `cargo test --workspace`, workspace/standalone formatting,
Python syntax, link and whitespace checks. Classify any new integration target.
Inspect profiling workloads and state whether production behavior or workload
APIs changed; a development exporter alone adds no interactive hot path.

Record minimal failures and portability trade-offs if measurements establish a
renderer defect. Keep policy changes separate from unsupported assumptions.
Archive this plan under `done/` when the authorized scope is complete.
