# WezTerm interruption and resume gate

## Status

**Complete (2026-10-02 UTC).** Builds on the completed
[full-process gate](WEZTERM_PROCESS_GATE.md). No production application,
renderer, provider, or public API changed.

## Measured results

The [final Luna baseline](../../../scripts/experiments/wezterm-headless/artifacts/interruptions/20261002T013500Z-73773-2fef6f31/result.json)
and [independent final-source run](../../../scripts/experiments/wezterm-headless/artifacts/lifecycle-lead-final/20261002T013557Z-76124-e91e9252/result.json)
passed with zero contract, transport, or cleanup failures. The lead run used two
actual Pluto PIDs, 76156 and 76458, against one isolated home/workspace and the
same persisted session. All three prompts traversed real terminal key routing
and the production OpenAI HTTP/SSE provider.

| Main checkpoint | Process | Native history rows |
| --- | --- | ---: |
| Startup composer | First | 0 |
| First partial answer, busy | First | 5 |
| Escape cancellation, idle | First | 6 |
| Second partial answer, busy | First | 11 |
| Active Ctrl+C confirmation | First | 12 |
| Active process exit | First | 15 |
| Resume startup composer | Second | 12 |
| Restored session, idle | Second | 12 |
| New prompt completed | Second | 17 |

All captures use the measured 40×10 pane. The final lead run retained 25 stable
checkpoint sets: nine main checkpoints and eight sets in each negative window.
Every set requires three distinct atomic generations. Prompt echoes, partial
answers, interruption notices, completion text, intervening blank rows, and their
physical order match a literal fixture block. The empty bordered composer has a
visible caret at column four on its input row, with matching native Lua and CLI
geometry/cursor data. Dynamic header/workspace labels, status/elapsed fields,
spinner frame, and window title are outside exact transcript equality; full raw
history/screen captures retain them. No additional glyph widths were needed.

Both held SSEs stayed open before the relevant key presses and ended with
observed peer EOF after Escape or active exit. Neither fixture sends a finish
frame for those partial responses. Exactly three provider requests contain the
expected full role/content sequence, including both saved partial answers and
both interruption annotations. The initial system prompt is retained and checked
for consistency within the run; its workspace-specific contents are not a
cross-run literal oracle. Only synthetic credentials are used; headers are not
logged and the receipt retains only authentication-presence/match booleans.

After cancellation, eight stable capture sets observed no follow-up request for
1.607 seconds. After process restart, eight sets observed no replay for 1.615
seconds before the third keyboard submission. These are bounded observations,
not assertions about all future time. The database backups contain exactly six
user/assistant message rows and two typed interruption records, with causes
`user_cancellation` and `process_ended`, and one `Idle` state for the same session.
Both Pluto processes exited zero and their actual PIDs were verified dead.

The [independent review](../../../scripts/experiments/wezterm-headless/artifacts/lifecycle-lead-final/20261002T013557Z-76124-e91e9252/lead-review.json)
reads raw snapshot generations and SQLite backups without importing the new
runner's assertions. It checks exact blank-separated transcript blocks,
composer/cursor/state, raw hashes, SQLite integrity, complete request contexts,
negative-window duration/counts, and unchanged session/workspace identity.

## Mutation and failure-path validation

Both [compiled production-source mutations](../../../scripts/experiments/wezterm-headless/artifacts/lifecycle-mutations/validation.json)
were rejected by the final gate and independent review:

- Stream cancellation saved an empty string instead of the accumulated partial.
- The SQLite idempotency comparison changed `entry_kind = 'turn_interrupted'`
  to `entry_kind != 'turn_interrupted'`, a comparison drawn directly from source.

Both first failed the exact persisted-entry check immediately after Escape. The
first lost the assistant draft; the second lost the typed interruption record.
Both still completed three requests, used distinct resumed processes, exited
zero twice, and cleaned up without infrastructure failures. Independent raw
review also rejected the missing restored draft or notice after restart. Source
and binary hashes, replacements, build logs, and restoration checks are retained.
The live production checkout was never mutated.

The [startup-failure check](../../../scripts/experiments/wezterm-headless/artifacts/lifecycle-gates/failure-cleanup-validation.json)
exercises the actual runner entrypoint with failures during model construction
and before server start. Both return promptly and retain failure receipts.
Reintroducing unconditional `HTTPServer.shutdown()` in an isolated runner copy
reproduced a hang when `serve_forever` had never started; the three-second guard
caught it and terminated the owned child. The accepted cleanup calls shutdown
and thread join only after server start. The isolated source was restored and
removed. A [resource audit](../../../scripts/experiments/wezterm-headless/artifacts/lifecycle-gates/resource-audit.json)
found no remaining owned mux/supervisor processes or runtime/shared-state roots.

An initial harness run rejected the correct transcript because its final oracle
listed both partials before both notices. The chronological oracle was corrected;
that failed receipt remains in the evidence archive. It was a harness failure,
not a production defect.

## Gates and remaining limits

`cargo test --workspace` passed 1,770 tests with three ignored. Formatting, xtask
clippy with warnings denied, Python compilation, seven invalid-option cases, and
three invalid finite-timeout cases passed. The existing process resize gate
passed its nine checkpoints and independent raw review after the shared-state
hooks. [Validation receipts](../../../scripts/experiments/wezterm-headless/artifacts/lifecycle-gates/)
retain the commands, outputs, and final-source hashes.

The 1024-case repaint sweep and CLI benchmark gates were not rerun: no production
layout, input, state transition, driver, scrollback, runtime, or profiler API
changed. No new integration-test target was added. Vendor calls use the already
verified pinned WezTerm APIs; resume/cancellation and wire/persistence definitions
were checked in actual repository source. Measurements remain macOS 27.0 arm64,
Python 3.14.6, and WezTerm `20240203-110809-5046fc22`.

The fixture covers plain assistant text, explicit Escape cancellation, and graceful
active shutdown followed by `--resume`. It does not cover abrupt process death,
approval modal precedence, tool/task cancellation, descendant-process cleanup,
`/resume` selection, arbitrary Unicode/cell attributes, or other platforms/releases.
Normal gate tiers remain unchanged. Sources, reports, and all receipts are
packaged using the [compressed evidence procedure](../../../scripts/experiments/wezterm-headless/README.md).

The sections below retain the original acceptance protocol.

## Boundary and extension point

The stable contract is keyboard-triggered cancellation, visible busy/idle state,
editable composer and cursor, exact persisted partial answers and interruption
causes, process exit, restoration in a second process, and exact model requests.
WezTerm pane/socket/Lua control and local OpenAI SSE framing remain private to
the experiment. Reuse the existing capture and ownership helpers where their
contracts fit; keep the existing resize scenario available unchanged. Add a
separate opt-in terminal lifecycle command with typed option classification.
Normal gate tiers and public application APIs remain unchanged.

Use a fresh isolated HOME/XDG/workspace, a port-zero localhost model, synthetic
credentials, and owned mux processes. The second Pluto process reuses only this
run's isolated home and workspace. No tools, external providers, or user
configuration participate. Preserve raw captures and exact request message
contents without logging wire headers or credentials.

## Acceptance

1. Submit a real prompt, stream a known partial answer, and hold the HTTP response.
   Assert busy state, partial text, and composer/cursor before pressing Escape.
2. Assert idle state and editable composer after cancellation, exact partial text
   and user-interruption persistence, and no automatic follow-up request. Observe
   client disconnection at the held HTTP stream rather than completing it for the
   client. An intentional disconnect is distinguished from fixture errors.
3. Submit a second prompt in the same process, proving composer reuse and exact
   restored context in the request. Hold a second known partial response and exit
   with the application's real double-Ctrl-C gesture. Verify zero exit, PID death,
   exact partial persistence, and process-ended interruption cause.
4. Launch a distinct Pluto PID with `--resume` against the same isolated home and
   workspace. Assert restored transcript, normalized idle state, composer/cursor,
   unchanged request count, and no implicit provider work throughout a bounded
   observation window. Send a new prompt and assert exact context and completion.
5. Retain three distinct agreeing atomic generations at stable checkpoints, full
   physical history/screen rows, database/state receipts, request records, child
   PIDs/status, and cleanup receipts. Unknown glyphs/serialization fail explicitly;
   measure any additional finite scalar widths before decoding them.
6. Independently reproduce, inspect raw evidence, and validate isolated compiled
   production-source mutations. Include partial-persistence removal and an
   operator/boundary mutation drawn from source. Reject them for semantic contract
   failures, with successful startup, transport, and cleanup. Never mutate the live
   production checkout.

## Failure modes and checks

Distinguish startup/configuration, transport, readiness, unsupported capture,
timeout, transcript/state/persistence, process identity, and cleanup failures.
Poll observable readiness at 40 ms; bounded negative observation is explicit
evidence over an interval, not a claim about all future time. Verify every owned
child dead and every owned mux/socket/runtime directory cleaned on success and
failure. Do not count a merely visible marker as a complete state transition.

Read actual provider, cancellation, persistence, resume, and pinned WezTerm APIs
before implementing their use. Run the existing process gate as a regression,
workspace tests, formatting, and xtask clippy. No production hot path or profiler
API is intended to change; reassess scoped gates if implementation finds a defect
requiring a production fix. Archive the plan under `done/` with measured results
and explicit limits when accepted; package receipts in the existing compressed
evidence archive while preserving every existing member.
