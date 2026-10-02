# WezTerm full-process gate

## Status

**Complete (2026-10-02 UTC).** Extends the completed
[application wrapping gate](WEZTERM_APPLICATION_WRAP_GATE.md) across the real
application process, keyboard routing, HTTP transport, and resize timers.
No production renderer, provider, or public API changed.

The completed [interruption and resume gate](WEZTERM_INTERRUPTION_RESUME_GATE.md)
adds partial-stream cancellation and a distinct resumed process using the same
isolated session. Its shared launch hooks preserve this resize scenario.

## Measured results

The final [Luna implementation run](../../../scripts/experiments/wezterm-headless/artifacts/process-development/20261002T002540Z-21219-2b59ecb3/result.json)
and [independent lead run](../../../scripts/experiments/wezterm-headless/artifacts/process-lead/20261002T002610Z-22527-59d1361d/result.json)
passed all nine checkpoints with zero contract, transport, or cleanup failures.
The [independent raw-snapshot review](../../../scripts/experiments/wezterm-headless/artifacts/process-lead/20261002T002610Z-22527-59d1361d/lead-review.json)
checked every selected generation without using the runner's assertion methods.
A [final-source reproduction](../../../scripts/experiments/wezterm-headless/artifacts/process-gates/final-process.json)
also passed after the finite timeout-validation cleanup, with independent raw review.

| Checkpoint | Geometry | Native history rows |
| --- | --- | ---: |
| Startup composer | 40×10 | 0 |
| First answer, idle | 40×10 | 46 |
| Second stream held | 40×10 | 51 |
| Narrowed and reconstructed while held | 32×10 | 74 |
| Rapid width cycle settled while held | 40×10 | 51 |
| Second answer completed | 40×10 | 51 |
| Third answer completed | 40×10 | 56 |
| Clean process exit | 40×10 | 59 |

Narrowing has two checkpoints: geometry settling and an explicit reflow
observation. Every checkpoint retains three distinct atomic snapshot generations.
The first answer must occupy exactly 43 physical rows at 40 columns and 65 at
32 columns, calculated independently from the fixture's literal words. Each of
the twenty numbered answer markers appears exactly once. The bordered empty
composer occupies the measured width-minus-one application area; its visible
caret is at column four on its input row, with matching CLI and Lua cursor data.

There are six geometry-confirmed width actions: one narrowing followed by five
consecutive 32↔40 actions. The lead run's rapid command start intervals were
15.45–15.89 ms, below the 75 ms quiet period. This establishes rapid input;
the test does not count internal reconstructions or claim a specific coalescing
count. The controlled HTTP response remains open through both resize checks.
Completion restores idle state, and a third real keyboard submission proves
composer reuse. Exactly three HTTP requests carry the expected prompt chain and
system/user/assistant roles. The database contains the exact six alternating
user/assistant messages. Pluto exits zero after its actual double-Ctrl-C gesture;
cleanup verifies its PID dead, removes the owned panes, stops the private mux
and model listener, and removes the isolated runtime directory.

The [native glyph probes](../../../scripts/experiments/wezterm-headless/artifacts/process-lead-glyphs/20261002T002201Z-12094/result.json)
verified fourteen finite scalars in both terminals with direct `A<glyph>B`
output, an unparked cursor, and three agreeing captures: `·↑↓─│╭╮╯╰✨❯◇◈◆`.
Only `✨` occupies two cells; the others occupy one. Measuring an application
composer's parked caret was rejected as insufficient evidence of native width.
Unknown scalars and escapes remain explicit capture failures.

## Mutation validation

Both isolated [production-source mutations](../../../scripts/experiments/wezterm-headless/artifacts/process-mutations/validation.json)
were rejected by the real process gate and independent raw review:

- The event-loop reflow guard additionally required the application to be idle.
- The source-derived deadline comparison changed `due <= now` to `due >= now`.

Both compiled successfully, completed all nine captures and three HTTP turns,
persisted the expected transcript, and exited zero with verified cleanup. Their
first contract failure is the held-stream reconstruction at 32 columns: expected
`REFLOW-CONTROL-START one two` with physical padding, but native reflow retained
`REFLOW-CONTROL-START one two thr`. These are semantic failures, not compilation,
startup, or transport failures. Mutation manifests retain source and binary
hashes, exact replacements, and restoration checks. Production sources were
never mutated.

## Validation and limits

`cargo test --workspace` passed 1,770 tests with three ignored;
`cargo fmt --check`, xtask clippy with warnings denied, Python compilation,
and seven invalid-option cases passed. The existing `terminal-compare`
regression passed all 14 scenarios and 67 checkpoints.
[Gate receipts](../../../scripts/experiments/wezterm-headless/artifacts/process-gates/validation.json)
retain the commands and output. The 1024-case repaint sweep and CLI benchmark
checks were not rerun: no layout, driver, scrollback, runtime, or profiling source
changed. There is no new integration target to classify.

Measurements remain macOS 27.0 arm64, Python 3.14.6, tmux 3.6b for glyph controls,
and WezTerm `20240203-110809-5046fc22`. The process gate itself requires only
WezTerm and Pluto. Vendor API signatures were checked in the pinned Lua mux and
MuxPane source; CLI help verified input, listing, and resize commands. Provider
wire types and route construction were checked in repository source.

Exact transcript/composer obligations exclude the root header and workspace
label, model/status fields, animation frame, elapsed clock, and window title.
Complete raw history/screen rows, blank rows, and cursor metadata are retained;
excluded fields are not erased from evidence. Stability compares the complete
controlled answer section, interactions, composer, geometry, and cursor.
Stale geometry and atomic snapshot races are retried with bounded 40 ms polling;
unsupported serialization is not retried as a transient condition.

The fixture emits plain assistant text and makes no tool calls. Cancellation,
restart/resume, process descendants created by tools, height changes, arbitrary
Unicode/cell attributes, and other OS/release combinations remain separate
coverage decisions. The initial direct-Python pane launch disappeared before a
snapshot; its cause was not isolated. The accepted launcher uses a shell with
quoted positional arguments and a private supervisor, retaining launch stderr
and the actual Pluto exit status. No GUI or global terminal configuration is used.

All receipts are preserved in the compressed evidence archive described in the
[reproduction guide](../../../scripts/experiments/wezterm-headless/README.md).

The sections below retain the original scope and acceptance protocol.

## Boundary and extension point

The stable test contract is physical history/screen rows, geometry, cursor,
submitted prompts, model request counts, streaming/completion state, persisted
transcript, and exit status. WezTerm Lua values, pane identifiers, socket control,
escape decoding, and keyboard injection remain private to the experiment.
A private local OpenAI-compatible HTTP/SSE fixture controls when a response ends;
its wire format does not become a production domain type. Read actual provider
wire definitions and pinned WezTerm source before implementing calls.

Expose a separate opt-in `cargo xtask terminal-process` command requiring explicit
server, WezTerm CLI, and Pluto binary paths. Keep the existing `terminal-compare`
command and normal gates unchanged. Classify options once with a closed enum;
unknown, duplicate, missing, or inapplicable options fail explicitly. No new
production terminal backend, provider configuration, integration-test target,
or public renderer API is needed.

Fresh HOME, XDG state, workspace, private socket, and port-zero model listener
isolate each run. Use only synthetic credentials and content. Do not log headers
or inherit developer credentials. No tool calls or external model access occur.

## Failure modes and observations

Distinguish configuration/startup, transport, input readiness, unsupported
serialization/glyphs, incomplete capture, geometry, transcript/reflow, timeout,
persistence, and cleanup failures. Retain commands, raw snapshot generations,
model requests, phase receipts, and stderr. Preserve blank physical rows and
the history boundary; never infer missing rows or silently strip unknown glyphs.

The real UI contains spinner/elapsed-time fields. Assert independently specified
transcript and composer projections, geometry, and cursor contracts; name any
dynamic fields excluded from equality. Measure additional finite glyph widths
before accepting their decoding. Poll observable readiness every 40 ms with
bounded deadlines. Stable checkpoint projections require agreeing observations
from distinct capture generations. Input must reach the actual key handler;
output title markers cannot be injected through application stdin.

## Execution and acceptance

1. Launch the real Pluto binary with a configured local HTTP provider, submit a
   prompt through the terminal, and verify the exact received request.
2. Complete a long first answer establishing wrapped cement history. Start a
   second answer and hold its HTTP stream open.
3. Resize while that stream remains open. Require canonical transcript wrapping
   at the new width before completion, proving the real event-loop timer ran.
   Exercise a rapid size cycle and retain action timestamps; do not claim resize
   coalescing unless the measured intervals establish it.
4. Release the response, assert idle/composer state and durable transcript, then
   submit a third prompt to prove reuse and exact request count. Assert the
   busy and idle sides of each transition. Exit cleanly and check persistence
   and owned process cleanup, including failure paths.
5. Independently reproduce. Exercise isolated production-source mutations of
   timer/reconstruction behavior, including an operator or boundary chosen from
   the source. A rejected capture must fail the semantic guard, not merely fail
   compilation or startup. Restore all production source after mutation runs.

Run the existing opt-in comparison gate as a regression, `cargo test --workspace`,
`cargo fmt --check`, and relevant Rust checks when changing xtask. The experiment
adds no application interaction, hot path, or profiling API; no profiler workload
change is expected. Reassess if implementation scope changes. Archive this plan
under `done/` with measured results and explicit coverage limits when complete.
