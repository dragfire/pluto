# WezTerm streaming and tool cancellation gate

## Status

**Complete (2026-10-02 UTC).** The preceding [process](WEZTERM_PROCESS_GATE.md)
and [lifecycle](WEZTERM_INTERRUPTION_RESUME_GATE.md) gates are committed as
`80f403d`. Continuous streaming reproduced the reported delayed cancellation;
the runtime fix and separate opt-in `terminal-cancel` gate are accepted.

## Final results

The [implementation run](../../../scripts/experiments/wezterm-headless/artifacts/cancellation-runtime-final/20261002T161520Z-56679/result.json)
and [independent final-source run](../../../scripts/experiments/wezterm-headless/artifacts/cancellation-lead-final/20261002T161643Z-60242/result.json)
passed with zero contract, transport or cleanup failures. The final fixture uses
an 80×24 pinned WezTerm pane, continuous paced/burst SSE text, real approval keys,
a shell with a live owned Python descendant, and a distinct resumed Pluto process.

| Final-source case | Sent chunks | Escape → peer closure | Escape → editable composer |
| --- | ---: | ---: | ---: |
| Original binary, paced | 21 | 0.015 s | 0.062 s |
| Original binary, bursty | 4,480 | 0.012 s | **3.178 s — rejected** |
| Fixed binary, paced | 21 | 0.021 s | 0.067 s |
| Fixed binary, bursty | 4,480 | 0.010 s | **0.101 s** |

These are local macOS debug-build observations under a two-second fixture budget.
The preserved [original binary run](../../../scripts/experiments/wezterm-headless/artifacts/cancellation-mutations/streaming-baseline/runs/20261002T161747Z-63221/result.json)
fails only burst responsiveness; its partial, approval, tool, restart and cleanup
contracts still pass. The fixed run saves 168 paced and 15,424 burst characters,
including every token observed before Escape, and sends eight exact requests.
Provider streaming never pauses for a stable capture and never sends completion
for the two cancelled responses. Connection closure and actual editable-composer
recovery use separate monotonic clocks and retained first-idle native captures.

Escape in the approval modal produces an `err` tool result, no marker execution,
one normal model follow-up and no whole-turn interruption. After approval through
key `1`, the shell and child share the owned process group; a workspace marker
proves execution. Escape saves `tool_cancelled` and `turn_interrupted` with
`user_cancellation`, kills both processes and starts no provider follow-up.

Pluto PIDs 60259 and 60767 exit zero. The second uses the same isolated home,
workspace and session, preserves all 18 database entries, displays the exact
latest 12 rendered blocks, and starts no work for 1.6 seconds before a new prompt.
Request eight contains the complete prior context and both original tool calls
and their denial/cancellation results; its answer persists and the composer is
editable. The full provider context deliberately exceeds the bounded display.

The independent [stream review](../../../scripts/experiments/wezterm-headless/artifacts/cancellation-lead-final/20261002T161643Z-60242/lead-stream-review.json)
and [tool/resume review](../../../scripts/experiments/wezterm-headless/artifacts/cancellation-lead-final/20261002T161643Z-60242/lead-tool-review.json)
perform 1,909 and 491 checks from raw native captures, literal physical rows and
blanks, raw SSE/request bytes, SQLite backups and process receipts. They import
only the foundational capture parser, not the cancellation runner assertions.
Negative windows repeatedly check native idle state and unchanged request counts:
1.6 seconds after each text cancellation and restart, 0.8 seconds after rejection
and tool cancellation. Those are bounded observations, not claims about all future time.

## Mutation and failure-path validation

Both [compiled source mutations](../../../scripts/experiments/wezterm-headless/artifacts/cancellation-mutations/)
fail semantically in the final gate and independent review:

- Approval Escape selects `AllowOnce` instead of `Reject`. The marker executes,
  the provider receives success instead of denial, and the exact typed transcript fails.
- Process-group `kill(-pid, SIGKILL)` becomes `kill(pid, SIGKILL)`, an operator
  mutation drawn from production source. The child survives with PPID 1 after
  Escape; the harness reports that failure and cleans up only its verified group.

Both mutants retain the streaming fix, complete eight requests, resume in a
second process and clean up without infrastructure failures. PID/PGID, start time
and full argv are recorded for the two owned processes and revalidated before
cleanup signals. Unverified members or reused identities are never signalled.
The private child script and its hash are retained. Production sources were never
mutated; isolated build sources were restored and hashes are recorded.

The actual runtime-handler test and named rendering seed also reject two
compiled isolated mutations: restoring per-chunk drawing and inverting the
cancellation predicate. The profiler uses the same runtime reducer and real
coordinator: four frames, 192 deferred chunks, 0.1 ms queue reduction and 0.7 ms
acknowledgement rendering in the retained local run. Existing benchmark targets compile.

[Constructor and pre-start failure checks](../../../scripts/experiments/wezterm-headless/artifacts/cancellation-gates/failure-cleanup-validation.json)
return infrastructure failures promptly with receipts. Unconditional server
shutdown in an isolated copy recreates a deadlock before `serve_forever` starts;
the three-second guard catches it and kills only its child. Every cleanup layer
is attempted even if an earlier layer raises. Unknown native scalars and controls
remain explicit capture failures.

Initial full runs exposed harness expectations, retained as failed receipts:
the selected modal uses exact reset-plus-reverse `0;7`; its Return hint needed a
native one-cell proof; an active tool legitimately retains an empty composer;
and visual resume is bounded to 12 rendered blocks. Only the queued-redraw delay
required a production change. The initial diagnostic's misclassified socket reset
also remains in the archive.

## Merge-gate fixture repair

The first gated merge aborted with master unchanged: the existing model-refresh
terminal test read an empty exit-status receipt. Shell redirection exposed the
file before `printf` filled it. The shared tmux launcher now writes to a sibling
pending file and renames the completed receipt; polling and malformed-status
errors remain unchanged. No application, provider or cancellation behavior changed.

The new shell/process guard pauses `printf` after redirection, verifies that the
final receipt is absent, then releases the writer and checks both the receipt
and the child's nonzero exit code. It rejects the original direct-redirection
race and a source-derived mutation forcing the shell exit code to zero. The
fixed model-refresh target passes all six tests; the repaired workspace passes
1,773 tests with 3 existing ignored diagnostics. Formatting is clean. The initial sandbox-restricted
rerun could not bind its mock HTTP or tmux sockets; the authorized rerun passes.
[Repair evidence](../../../scripts/experiments/wezterm-headless/artifacts/merge-exit-status-gates/)
preserves the aborted merge, mutations, sources and validation logs in the archive.
No profiler changes are needed: only the test launcher and its guard changed.

## Gates and limits

The original cancellation validation passed 1,772 workspace tests with three existing ignored diagnostics.
The scoped CLI gate passes 834 tests, including mock-model and real tmux tests,
with one existing ignored exporter. The 1,024-case repaint sweep passes five
properties; the all-feature/all-target framework gate passes 229 tests/examples.
CLI and framework clippy/check gates, benchmark targets, formatting, xtask clippy,
Python compilation and 16 invalid-option checks pass. The preceding process and
lifecycle gates pass with independent reviews of nine and 25 checkpoint sets.
No required gate was skipped. [Validation receipts](../../../scripts/experiments/wezterm-headless/artifacts/cancellation-gates/)
retain the commands, logs, source/executable hashes and resource audit.

The private parser adds only the directly observed SGR `0;7` and measured finite
one-cell glyphs. All 36 native captures of the preceding 12 comparison cases
have identical projections under the old and new parser; six unsupported
near-neighbor renditions still reject. No framework renderer policy or vendor
API changed. The runtime predicate adds no recurring allocation; the profiler
shares the production reducer rather than duplicating the policy.

Coverage remains macOS 27.0 arm64, Python 3.14.6 and pinned WezTerm
`20240203-110809-5046fc22`. The stream is plain controlled text, and the owned
shell has one long-lived descendant. This does not establish timing for paid
providers, arbitrary Markdown/reasoning loads, larger process trees, abrupt
process death, every Unicode/attribute, other platforms or release builds.
Normal gate tiers remain unchanged. Sources and reports are committed alongside
compressed evidence, preserving every earlier archive member. Restore receipts
using the [archive instructions](../../../scripts/experiments/wezterm-headless/README.md).

The sections below retain the accepted implementation boundary and protocol.

## Boundary and extension point

Stable contracts are real Escape routing, approval rejection versus whole-turn
cancellation, live response progress, cancellation timing, exact durable partial
and tool records, owned process-tree death, composer availability, and restoration
without implicit work. WezTerm control, native captures and finite glyph widths,
and OpenAI SSE/tool-call wire shapes remain private to the experiment. Reuse the
existing process ownership/capture helpers with narrow real hooks when needed.
Add a separate opt-in `terminal-cancel` command with typed option selection.
Preserve the comparison, resize, and held-prefix lifecycle scenarios and normal
gate tiers.

Every run has isolated HOME/XDG/workspace, private mux sockets, and a localhost
port-zero model. Only synthetic credentials enter the application. Tool commands
write only into the owned workspace; launch owned descendants with recorded PID,
process-group and command identities. Approval is exercised through actual key
routing; never silently configure permission bypasses. Keep commands and side
effects reviewable. Unknown captures, glyphs, configuration, or protocol behavior
fail explicitly. Verify actual provider/tool/cancellation and pinned terminal API
definitions before implementation.

## Continuous text cancellation

Exercise at least a paced stream and a bursty stream, keeping text chunks flowing
until Pluto disconnects. Prove provider send progress and visible application
progress across distinct native generations before Escape; do not pause or finish
the response to obtain stability. Measure key-command start/finish, peer disconnect,
idle composer, and persisted partial state with monotonic timestamps. The initial
local regression budget is two seconds from injection start to idle editable
composer; report transport and UI timings separately. This is a fixture threshold,
not a provider-wide performance guarantee.

After cancellation, require the saved assistant text to be a valid nonempty prefix
of the fixture sequence that includes the text already observed on screen. Reject
late success output and automatic follow-up. Assert the new prompt's provider
context includes the preserved partial and user-interruption annotation. Investigate
any delay or hang through the real production path before changing production
code; a failed timer or terminal CLI command is not a cancellation diagnosis.

## Tool acceptance

1. A local model requests a workspace marker-writing tool. Assert a visible
   approval modal, unavailable composer, appropriate cursor, and unchanged request
   and side-effect counts before choosing Escape. Require a rejected tool record,
   no marker or tool execution, exactly one expected model follow-up, completion,
   and composer reuse. Approval Escape must not become whole-turn cancellation.
2. Request a cancellable shell process tree. Choose approval through the actual
   modal. Prove parent and descendant started, a workspace control side effect
   succeeded, and the provider did not continue while the tool was running.
   Escape must cancel the turn, remove the modal, restore idle composer, kill
   the owned process group, save typed tool cancellation plus turn interruption,
   and start no follow-up request. Reject late successful results.
3. Exit and start a distinct Pluto PID with `--resume` against the same isolated
   home/workspace. Assert the exact restored latest 12 transcript blocks and idle state, the same
   session, no new model request or repeated execution during a bounded window,
   dead prior descendants, and successful new-prompt reuse with valid tool-call
   and tool-result context.

The production bootstrap deliberately limits visual replay to 12 rendered
blocks (`RESUMED_BLOCKS_SHOWN`); assistant tool-call-only messages contribute no
visible block. This fixture has 16 durable visible blocks before restart, so
replay starts with the paced follow-up answer and retains the burst and tool
blocks, including two interruption notices. All 18 database entries and full
provider context must survive. Transient approval rejection notices are not
stored transcript blocks and must not reappear on restart.

## Reproduced streaming delay and accepted fix

Independent probes of the production debug binary measured paced text cancellation
at 0.06–0.12 seconds. With 128 text chunks per 20 ms burst, connection closure
took about 0.03 seconds but the idle composer took 4.62 seconds. The UI continued
rendering each queued chunk before it received the engine acknowledgement.
This establishes a local delayed UI acknowledgement, not an ineffective provider
cancellation. Retain the raw probes, including the first diagnostic's incorrectly
classified socket reset, and repeat with the completed gate.

The isolated candidate reduced the same diagnostic's burst recovery to 0.112
seconds while retaining the exact nonempty prefix, so the runtime policy is now
implemented: reduce every queued text/reasoning chunk in order during cancellation
and defer its ordinary redraw. Key routing, ticks, tool records, other messages,
and the acknowledgement redraw remain intact. The engine remains responsible for
cancellation and durable partial persistence; the UI never declares Idle before
its acknowledgement. No new configuration or provider extension point is needed.
The runtime message reducer is shared with the profiler; provider wire and engine
cancellation do not depend on it.

The 80×24 continuously flowing fixture independently reproduced a 3.148-second
baseline delay after a 0.008-second transport disconnect. The fixed binary recovered
in 0.099 seconds after a 0.010-second disconnect. The paced case recovered in 0.078
seconds. Both runs used 128 chunks per 20 ms burst, with at least 4,096 sent chunks
and advancing native generations before Escape. These timings are local debug-build
observations. Exact SQLite state, pre-Escape visible tokens, physical transcript
rows and blanks, provider context, and post-cancel reuse passed independent review.

The actual runtime handler regression drives Escape through terminal translation
and the effect executor, observes `CancelRequested`, and drains 192 text chunks plus
reasoning before acknowledgement. A named rendering seed uses the same production
message reducer and coordinator over a counting backend. Both guards fail against
restored per-chunk drawing and an inverted cancellation predicate; isolated sources
were restored. The profiling workload performs four frames instead of the mutant's
196, retains every queued chunk, and measures queue reduction and final rendering.
Existing renderer and allocation benchmark targets compile without API shims.

Validation so far: 1,772 workspace tests pass (three existing ignored tests), 834
CLI tests pass (one existing ignored exporter), the 1,024-case repaint sweep's five
properties pass, and 229 framework tests/examples pass under all features/targets.
Formatting, CLI clippy with benchmark targets, and xtask clippy pass. The prior
process resize and held-prefix lifecycle gates also pass, with independent reviews
of nine and 25 stable checkpoint sets respectively. Full tool scenarios, final
source capture and failure cleanup checks also pass as recorded above.

## Validation and failure modes

Retain full raw native history/screen generations, physical blank rows, exact
request/tool-call content, SQLite backups, timestamps, PIDs/PGIDs/command identity,
side-effect counters, process status, stderr, and cleanup receipts. Moving stream
readiness is a separate protocol from three-generation stable checkpoint equality.
Measure additional finite glyphs natively before allowing their parsing. A volatile
modal must not enter native history or destroy the pre-modal transcript.

Distinguish startup, transport, capture, readiness, approval routing, responsiveness,
durability, tool/descendant cleanup, restart/replay, and final cleanup failures.
Verify ownership before failure cleanup kills a descendant; kill only this run's
process group. Independently reproduce and review raw captures/backups. Exercise
isolated source-derived mutations of approval routing and process-group cleanup,
including an operator/boundary mutation; restore isolated sources. A deliberately
surviving child must be reported as a semantic failure and cleaned up by the harness.

Run workspace tests, formatting, xtask clippy, Python checks, and the affected
existing opt-in gates. If production UI/runtime/rendering changes are required,
read scoped rules, add a named regression, verify it fails against the defect,
and run the corresponding terminal, repaint, framework and profiling/benchmark
gates. Record profiler impact rather than assuming none. Move this plan to `done/`
with measured results and limits, and preserve all earlier archive members when
packaging new compressed evidence.
