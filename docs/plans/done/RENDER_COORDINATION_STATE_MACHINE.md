# Rendering coordination: one reconstruction owner and explicit transitions

## Status

**Complete (2026-09-30).** All six phases are resolved. Phase 4 changed no
code — its substance landed with Phase 2 — and recorded one finding:
`Coverage.top` is load-bearing in no test, for an arithmetic reason given
under that phase. It is a candidate for removal by a separate decision.

The later [WezTerm headless feasibility investigation](WEZTERM_HEADLESS_FEASIBILITY_HANDOFF.md)
measures capture and resize independently. It changes no renderer policy or
coordination lifecycle; the `Coverage.top` decision remains separate.

Phase 2 landed on `wip/transcript-preservation-property`; what it took, the tests
that hold it, the mutations they catch and the cost it added are recorded in
`done/TERMINAL_RENDERING_CONFIDENCE.md` under "One reconstruction owner, and
what it took". In outline:

- `FrameDriver::render*` returns `FrameOutcome::{Drawn, ReconstructionRequired}`
  with a typed reason, asked before any output and before the emission watermark,
  the coverage record or the viewport move.
- `on_resize`, `pending_resize` and the driver's `resize_reflow_max_rows` are
  deleted, not renamed. Reconstruction is issued through
  `render_reflow_with_emission`; callers must not pass `ResizeReflow` to
  `render_with_intent`, which checks this with a debug assertion.
- `ActiveRenderer` answers every refusal with `state.reflow_frame` under its own
  retention bound and reports the `ReplayScope` that call produced — one policy
  for the reconstruction it schedules and the one a refused frame asks for.
- A deferral is reported, the timer disarms rather than retrying, and the first
  frame that uncovers the transcript re-arms the request. A refusal arriving while
  the request is already blocked draws the volatile block and places no history,
  rather than formatting the bounded history again to rediscover the same overlay —
  disarming the timer stops the scheduled retry, not this one.
- A reconstruction that ran discharges the request whichever door it came through.
  Discharging only in the event loop's scheduled path left a refusal-driven replay
  with a timer armed for a duplicate purge, and a completed replay with `blocked`
  still set.
- `ActiveRenderer` is generic over its backend so the coordination itself is
  tested at the coordinator (`runtime::renderer::coordination_tests`), because no
  driver test can show which history answered a refusal.

One preflight belongs to the driver rather than to this phase, and it is the
subtle part: the refusal has to be decided from the coverage the frame *leaves*,
not the coverage it finds. A frame that grows an overlay over band rows and appends
cement at once creates both together, and a check reading the old count draws it.
`geometry::live_top` and `FrameDriver::rows_above` are single owners for that
prediction so the preflight cannot disagree with the layout.

The `reflow_deferred` boolean this phase's brief suggested removing survived
Phase 2: the event loop read it to decide whether to record the reflow as
done. Phase 3 removed it with the rest of the lifecycle flags; the event loop
now matches the `ReflowOutcome` that `reconstruct_now` returns.

The status above records Phase 2 as completed in this worktree. The remaining
phases are proposed and must be reconciled with the renderer and concurrent edits
before they begin.

The immediate goal is to make resize and overlay transitions correct by
construction at their coordination boundary. This complements
`done/TERMINAL_RENDERING_CONFIDENCE.md`, which has since completed: its tmux
conformance gate and ordered transcript sweep are separate work, not implicitly
completed by this plan, and completing them did not implement these phases.

## Problem and intended behavior

The application owns canonical transcript content and its replay policy. The
terminal driver owns emission and physical placement. Both used to decide whether
to reconstruct history: the runtime scheduled a bounded replay, while the driver
could promote an ordinary update to a reconstruction using its own row cap. Phase
2 removed the second owner; the rest of this section is the problem it solved.

That creates contradictory states. The runtime can regard reconstruction as
blocked while the driver still considers resize pending. On overlay dismissal,
the driver can purge and replay with its own policy before the runtime schedules
the intended reconstruction. A subsequent correct frame hides the incorrect
intermediate operation from final-state tests.

The desired behavior is:

- One owner decides whether and when reconstruction runs and which content it
  retains. For Pluto, that owner is the runtime rendering coordinator.
- Ordinary updates and resize previews never silently become reconstruction.
- A covering overlay suspends reconstruction without periodic history
  formatting. Relevant input or geometry changes can make it eligible again.
- The first eligible reconstruction uses the application's prepared history,
  including the root header outside the configured transcript-tail cap.
- Saved transcript placement refers to the layout it actually describes.
  Filtering an overlay and reconstructing beneath one are distinct operations.
- Tests observe emitted operations and terminal content at intermediate
  transitions, as well as after the sequence completes.

## Scope and boundaries

The stable framework boundary remains `Backend`, semantic terminal commands,
structured render lines, and explicit replay execution. The application-specific
parts are canonical content, session-header retention, replay limits, and runtime
scheduling. Keep those parts in `pluto-cli`.

Responsibilities after the change:

| Component | Owns | Must not own |
| --- | --- | --- |
| Runtime rendering coordinator | Reconstruction lifecycle, scheduling, selection of prepared history, interpretation of execution outcomes | ANSI encoding or physical row placement algorithms |
| Application history formatter | Canonical history selection, header retention, tail limits, matching emission watermark | Terminal writes or retry scheduling |
| Frame driver and viewport geometry | Explicit emission, clipping, scroll regions, coverage placement, execution outcome | Pluto retention policy, debounce timers, implicit reconstruction from an update |
| Backend | Encoding and terminal I/O | Transcript policy or reconstruction scheduling |
| Test harness | Controlled inputs, captured commands/content, deterministic time | A second copy of the production transition algorithm |

The existing backend boundary is also the testing extension point. Make the
runtime coordinator usable with an injected backend inside the crate; retain the
normal production constructor. Do not add a public plugin interface, registry,
or general-purpose rendering service for this work.

Expected failures are explicit: unavailable replay space, terminal output errors,
and failed test readiness. Unavailable space preserves the reconstruction
request without purging. Output errors propagate with useful context and must
not mark reconstruction complete. Test readiness timeout is an error with the
last observation, not a successful capture.

## Non-goals

- Replacing the terminal model, Crossterm, or the frame compiler.
- Changing session-header retention, replay-limit semantics, or overlay UX.
- Rewriting the transcript/reducer architecture.
- Implementing every phase of the terminal-confidence plan.
- Broad comment cleanup or unrelated source refactoring.
- Building a generic state-machine framework or introducing types that have no
  enforced transition or actual caller.

## Invariants to establish before editing

1. Every purge is attributable to an explicit reconstruction request. Neither
   an ordinary update nor a preview may issue a purge because of hidden driver
   state.
2. The replayed rows and the committed watermark describe the same prepared
   history. The driver does not re-truncate application-prepared history.
3. A deferred request does not become completed, disappear, or execute through a
   different policy on the next frame.
4. Once coverage blocks reconstruction, advancing time alone does not trigger
   repeated attempts or repeated canonical-history formatting.
5. When coverage ceases to block, the coordinator selects reconstruction before
   emitting a frame that could take an implicit or conflicting restoration path.
6. Filtering alone does not invalidate the original covered placement. A
   successful reconstruction does invalidate it and establishes the placement
   that subsequent coverage must preserve.
7. At unobscured checkpoints, retained transcript content has the expected order
   and multiplicity across history and screen. Legitimately repeated content
   remains repeated; comparison does not strip meaningful whitespace.
8. A failed output transaction never advances the logical state to completed.
   Do not claim terminal rollback: some bytes may already have reached the pane.

## Phase 1 — Reconcile the source and capture the failing handoff

**Status (2026-09-30): satisfied by Phase 2's landing.** The regression this
phase asks for is `runtime::renderer::coordination_tests`, which drives the
real coordinator over a `VirtualTerminal`: `blocked_by_a_filling_overlay`
builds the bounded replay, full-height picker and covered append; three tests
then cover deferral, controlled-time quiet (`reconstruction_entries` does not
move across repeated covered updates, and the deadline stays disarmed),
dismissal through the real `UiEvent::Key(Key::Esc)` path, and the absence of a
second purge afterwards. No separate pre-Phase-2 baseline test was written,
because Phase 2 had already removed the defect by the time this phase was
reached; the mutations recorded under Phase 3 take its place.

The transition analysis this phase asks for, as the state existed before
Phase 3:

| Field | Set by | Cleared by | Read by |
| --- | --- | --- | --- |
| `pending_until` | `observe_resize`, `schedule_immediate_reflow`, `postpone_reflow` | `mark_reconstructed`, `mark_blocked` | `reflow_due`, `resize_pending`, `resize_deadline`, `preview_due` |
| `preview_dirty` | `observe_resize`, `mark_preview_dirty` | `mark_previewed`, `mark_reconstructed`, `mark_blocked` | `preview_due` |
| `blocked` | `mark_blocked` | `observe_uncovered`, `mark_reconstructed` | `render`'s refusal guard |
| `reflow_deferred` (on the renderer) | `reconstruct` | `reconstruct` | the event loop's `Reflow` arm |
| `followup_recheck_pending` | `mark_reflowed` | `observe_resize`, `take_followup_recheck` | the event loop's `Reflow` arm |

Three of those describe one fact. The contradictions they allowed:

- `schedule_immediate_reflow` armed `pending_until` without clearing
  `blocked`, so a theme swap or `/clear` under a full-height overlay left the
  request scheduled *and* blocked. The timer then spent one bounded-history
  formatting on an overlay guaranteed to refuse it, while the refusal route —
  reading only `blocked` — still deferred.
- `reflow_deferred` was a second copy of `blocked`, written in the same
  statement and read by a different caller.
- `followup_recheck_pending` was set by `mark_reflowed` and taken by the next
  statement in the same arm, so it could never read anything but `true`.

Read root and crate-scoped instructions, inspect the current diff, and identify
which fixes and regression tests already exist. Do not duplicate tests merely
because this plan names their scenarios.

Trace the actual production sequence through `event_loop.rs`,
`ActiveRenderer::observe_resize`, `ActiveRenderer::render`, and `FrameDriver`.
Record where each pending flag is set, consumed, and cleared. Include ordinary
updates while covered, filtering, dismissal, another resize, and output failure.
Put this transition analysis in the implementation PR or this plan, not long
comments above each method.

First add or strengthen a deterministic regression at the coordinator boundary:

1. Create canonical history larger than a small replay cap, with a root header
   and distinguishable retained rows.
2. Render it, open a full-height overlay, and send the real resize notification
   through the coordinator. Do not bypass the driver's resize notification if
   that is still part of the implementation under test.
3. Let the coordinator attempt reconstruction and observe deferral.
4. Keep the overlay open and advance controlled time. Assert there is no
   recurring replay preparation or purge after the blocked state is reached.
5. Dismiss or sufficiently filter the overlay through the real state/input path.
6. Inspect the first output after eligibility returns. Assert there is no
   generic-policy purge before the caller-prepared reconstruction, and the
   header and retained tail survive with their expected order and multiplicity.
7. Complete the sequence and assert that reconstruction is not repeated by an
   unrelated subsequent update or stale timer.

The existing tests of `TranscriptReflowState` are useful unit tests, but they do
not satisfy this requirement: manually calling `mark_blocked()` and
`observe_uncovered()` bypasses the integration whose ordering is in question.

Use the existing backend abstraction to expose the coordinator to a recording
backend and the virtual terminal. A private generic coordinator or a small
separation of coordinator from stdout construction is acceptable. Verify actual
`Backend` error bounds and constructor signatures from source before choosing
the implementation. Do not copy production routing into the test harness.

For deterministic scheduling, prefer passing the observation time into existing
scheduling methods. Introduce a clock abstraction only if direct time injection
cannot cover the real path without duplicating it. Tests must control elapsed
time rather than sleeping through debounce periods.

Exit criterion: the test exposes the erroneous handoff on the affected baseline,
with an assertion about output or retained content, not just an internal flag.

## Phase 2 — Give the coordinator exclusive reconstruction authority

**Done.** See the status block above; the brief below is kept as the record of
what was asked for.

Remove the driver's ability to promote an ordinary update into reconstruction.
Audit `on_resize`, `pending_resize`, `render`, `render_with_intent`, and
`render_reflow_with_emission`, together with every caller in runtime code,
examples, tests, profiling, and benchmarks.

The driver should support explicit execution of ordinary updates, previews, and
prepared reconstruction. It may report that execution cannot proceed, but it
must not independently schedule another reconstruction or substitute another
history selection policy.

Prefer removing obsolete driver scheduling state and generic cap handling once
callers are migrated. A compatibility wrapper must not preserve the implicit
behavior under a different name. Framework examples and driver tests should
request replay explicitly with the history they own.

Keep prepared replay data and its emission watermark together at the call
boundary. Use existing types if their contract is sufficient; add a small type
only if it prevents mixing a replay with the wrong watermark. Do not let a
framework type depend on Pluto's session-header representation.

Execution must report a meaningful outcome such as reconstructed or deferred.
Match it exhaustively at the coordinator. Prefer returning the outcome directly
to the code that needs it over retaining a second `reflow_deferred` boolean that
another caller must remember to read.

If the driver must defend against insufficient replay space, make that check
before any destructive terminal command. Verify the behavior when ordinary
live content, not just a palette, consumes the available space. Do not silently
purge history merely because the motivating case was an overlay.

Exit criterion: no driver update path can purge native history, and all explicit
reconstruction callers provide or deliberately select their own replay policy.

## Phase 3 — Represent the lifecycle explicitly and suspend without polling

**Status (2026-09-30): done.**

`ReflowLifecycle` is the single private state: `Idle`, `Scheduled { due,
preview_owed }`, `Blocked`. `pending_until`, `preview_dirty`, `blocked` and
the renderer's `reflow_deferred` are gone — the deadline and the owed preview
are payloads of `Scheduled`, so "scheduled and blocked at once" is now
unrepresentable. `followup_recheck_pending` is deleted outright; the event
loop schedules its one recheck directly on the `Reconstructed` outcome.

The remaining three fields are independent, not duplicates:
`last_observed_size` and `last_reflowed_size` answer "which geometry" rather
than "owed or not" and are read while the lifecycle is `Idle`;
`resize_during_stream` records that a resize happened during a turn, which
outlives the reconstruction that resize scheduled.

Two behavioural changes fell out of removing the contradiction:

- A theme swap, `/clear` or a stream-completion request arriving while blocked
  now **coalesces into the block** instead of arming a deadline. None of them
  changes the coverage that blocked the request, so the old deadline bought
  exactly one bounded-history formatting for the same overlay to refuse. The
  request is not lost: `reflow_frame` formats from current state, so the
  reconstruction that runs when a frame uncovers the transcript replays the
  new theme or the cleared transcript.
- A **resize** while blocked is the exception and still schedules, because it
  changes the geometry the coverage was measured against.

Reconstruction left the ordinary draw path. `ActiveRenderer::render` takes
`FrameRequest { Update, ResizePreview }`, which has no reconstruction variant,
so routing one through the draw path is a type error rather than a convention;
`reconstruct_now` is the scheduled door and returns `ReflowOutcome` for the
caller to match exhaustively. The "pane too narrow to lay out" guard moved
from the event loop into `reconstruct_now`, so one owner decides when the
request becomes due again.

Mutations, both restored:

| Mutation | Failing test |
| --- | --- |
| `schedule_immediate_reflow` arms a deadline regardless of the block (the pre-Phase-3 behaviour) | `a_theme_swap_while_blocked_arms_no_deadline_of_its_own` |
| `reflow_due`'s `due <= now` weakened to `due < now` (drawn from the code, not the defect list) | five, including `trailing_deadline_moves_and_observed_is_not_reflowed` and `a_resize_while_blocked_schedules_a_fresh_attempt` |

Gates: `cargo test --workspace`, `PROPTEST_CASES=1024 repaint_invariants`,
`cargo fmt --check`, and clippy with warnings denied on both crates are clean.

The brief this phase was written from follows.

Replace overlapping lifecycle flags with one private, typed state. A sensible
starting shape is idle, scheduled, and blocked by coverage; exact variants and
payloads should follow the transitions found in Phase 1.

| Current state and event | Required behavior |
| --- | --- |
| Idle + resize | Schedule according to the existing debounce policy; allow preview |
| Scheduled + another resize | Coalesce to the latest dimensions and update the deadline |
| Scheduled + due, replay space available | Prepare application history once and execute reconstruction |
| Scheduled + due, covering overlay | Preserve the request and enter blocked state without a retry timer |
| Blocked + time advances | No history preparation or reconstruction retry |
| Blocked + covered navigation/update | Render necessary volatile changes; remain blocked |
| Blocked + frame becomes eligible | Select explicit reconstruction before emitting the uncovered update |
| Blocked + another resize | Reevaluate geometry under the existing preview/debounce contract; retain the request |
| Successful reconstruction | Commit watermark and reconstructed size, then schedule only the existing required recheck |
| Output error | Propagate failure; do not record successful reconstruction |

Keep genuinely independent facts, such as the last observed dimensions, separate
from the lifecycle. For every remaining flag, state why it is independent rather
than a duplicate representation of a state or transition.

Eligibility should be checked using live layout and geometry before formatting
the bounded canonical history when practical. Reuse the established overlay
classification; do not scatter palette-specific predicates through the runtime.

Observe eligibility before dispatching output. Disarming a runtime timer is not
sufficient if an ordinary driver update is emitted before the coordinator
recognizes that reconstruction must resume.

Audit theme changes, transcript clearing, stream completion, repeated same-size
notifications, and late size rechecks. They already request reconstruction and
must continue to coalesce correctly. Do not introduce a "reason" enum unless
different reasons actually require distinct selection or failure behavior.

Exit criterion: one lifecycle controls scheduling and execution, and a covered
idle pane does no reconstruction work merely because time passes.

## Phase 4 — Give covered placement an explicit lifetime

**Status (2026-09-30): satisfied by Phase 2, with one finding.** No code
changed in this phase; the audit is below.

`covered_top` as a loose driver field is gone. `TranscriptPlacement` owns the
partition `placed = banked + covered_before + displayed + covered_after`, and
every transition is a named method on it — `appended_through_band`,
`covered_above`, `clipped_by_resize`, `redrawn_from_tail`, `restored`,
`reconstructed`. Only `banked_directly` is called from outside that impl. The
four lifecycle requirements map onto real operations:

- Beginning coverage records `Coverage { top, cement_rows }`, keyed on an
  overlay appearing over a frame already on screen.
- Filtering and regrowing keep it, because the key is the overlay appearing,
  not its height.
- `render_explicit`'s purge branch re-establishes it from the reconstructed
  placement when an overlay is still up, rather than clearing it.
- The close reads it and the same frame sets `self.covered = None`, so no
  later frame can reuse it.

A row number alone was already known to be insufficient: `cement_rows` exists
so a record taken before cement arrived under the overlay is discarded rather
than applied to a longer transcript. There is no unused generation field.

Both named regressions are present and pass:
`filtering_an_overlay_after_a_resize_keeps_the_transcript` and
`filtering_an_overlay_without_a_resize_keeps_the_transcript`. This phase adds
`a_shorter_overlay_returns_the_live_block_to_the_row_it_covered`, the
"transcript longer than the pane" case the brief asks for alongside the
fitting one — a non-filling overlay over a banked transcript, asserting the
restored block's row as well as content. It pins that contract; it does not
discriminate the saved anchor, which the finding below covers.

**Finding: `Coverage.top` is load-bearing in no test.** Replacing the restore
anchor with `None` outright passes `cargo test --workspace`, the proptest
sweep and every tmux target. The reason is arithmetic, not missing coverage:
the anchor is consulted only when `layout_from_anchor` puts the block *below*
the covered top, and it is discarded whenever `cement_rows != history.len()`.
With no cement arriving during coverage, `placeable.len()` equals the band
height the overlay covered, so the recomputed anchor reproduces `covered_top`
exactly; with cement arriving, the filter drops the record. The duplication
the geometry comment describes is prevented by the `already_banked` count that
replaced the earlier proxies, which the comment there half-says already.

The code is left as it stands. Deleting `Coverage.top` looks correct on this
argument but it is one reading of a path with a documented historical bug, and
removing a safety net on an argument derived in one sitting is the wrong
trade. It is a candidate for removal with a separate decision, not a silent
one.

Keep placement ownership in the framework's driver/geometry layer. The runtime
must not calculate covered row numbers or import layout repair details.

Replace the loose interpretation of `covered_top` with an explicit coverage
record or state whose operations correspond to real transitions:

- Beginning coverage records the transcript placement being covered.
- Filtering and regrowing without reconstruction retain that relationship,
  even if the volatile block changes height.
- Successful reconstruction replaces the old relationship. If an overlay
  remains open, establish the record from the newly reconstructed placement.
- Restoration consumes the applicable record; a later ordinary frame cannot
  reuse a stale one.

Prefer a single owner and a small coverage type over adding a boolean at each
call site. If a placement token or generation is necessary to distinguish old
and reconstructed layouts, it must be checked or consumed by the API. An unused
generation field documents the problem without enforcing anything.

Do not assume a row number alone is sufficient. Verify its relationship to the
visible/history split in all required scenarios. Add only the information needed
to preserve that relationship; avoid a general terminal-row ownership system
unless the simpler representation demonstrably cannot express the invariant.

Preserve both driver regressions already introduced:

- Resize under a full overlay, filter it smaller, expand it, then close.
- Without resizing, open a full overlay, filter it shorter than the original
  live block, expand it, then close.

Use transcript longer than the pane as well as a fitting transcript. The second
sequence previously duplicated row 07; clearing the record during reconstruction
also failed the first sequence. Neither "always retain" nor "always invalidate"
is an adequate lifecycle rule.

Exit criterion: placement transitions are centralized and both directions remain
correct without requiring callers to repair a raw anchor manually.

## Phase 5 — Verify sequences at the boundary they cross

**Status (2026-09-30): done, with two surviving mutations recorded.**

Every row of the matrix below has a test. Two were added here; the rest
landed with Phases 2 to 4 and are named rather than duplicated.

| Scenario | Test |
| --- | --- |
| Full overlay → resize → close | `a_deferred_reconstruction_stays_pending_and_is_re_armed_when_uncovered`, `resizing_under_an_open_palette_loses_no_transcript_row` (tmux) |
| Covered idle after deferral | `a_blocked_request_is_not_re_entered_by_a_refused_update` |
| Resize → filter → regrow → close | `filtering_an_overlay_after_a_resize_keeps_the_transcript` |
| Filter → regrow → close without resize | `filtering_an_overlay_without_a_resize_keeps_the_transcript` |
| Repeated resize while blocked | `repeated_resizes_while_blocked_coalesce_into_one_reconstruction` **(new)** |
| Theme or clear while covered | `a_theme_swap_while_blocked_arms_no_deadline_of_its_own` |
| Header plus tail beyond replay cap | `the_reconstruction_replays_this_renderers_bounded_history` |
| Update after completion | `a_scheduled_reconstruction_discharges_a_block_it_replayed_past` |
| Output failure during reconstruction | `an_output_failure_during_reconstruction_does_not_discharge_the_request` **(new)** |
| Open → resize → dismiss in tmux | `palette_round_trip_preserves_transcript_across_terminal_size_matrix` |

The output-failure test is the coordinator half of invariant 8; the driver
half — cleanup attempted at every failing boundary — is
`every_reflow_backend_failure_attempts_terminal_cleanup`. Neither claims
terminal rollback: bytes may already have reached the pane. What is asserted
is that the lifecycle did not reach `Idle` and no reconstructed size was
committed.

### Mutations

| # | Mutation | Result |
| --- | --- | --- |
| 1 | A refused frame is not answered by the coordinator (`render` returns `Ok(())` instead of reconstructing) | six coordination tests failed |
| 2 | Generic suffix truncation: `render_history_tail` stops retaining the root header | five failed, including `history_tail_keeps_the_initial_header_before_a_bounded_suffix` |
| 3 | `mark_blocked` re-arms the deadline instead of blocking | eight failed, plus `a_blocked_request_costs_nothing_until_the_transcript_is_uncovered` |
| 4 | Coverage record keyed on the full-height threshold (`overlay_fills_viewport`) rather than on an overlay appearing | **survived every gate** |
| 5 | Reconstruction clears the coverage record instead of re-establishing it | **survived every gate** |
| 6 | `reflow_due`'s `due <= now` weakened to `due < now` (drawn from the code) | five failed |

Mutations 4 and 5 both concern `Coverage.top`, and the Phase 4 finding above
explains why they survive: the field has no observable effect given the
`already_banked` count. They are recorded as surviving rather than
rationalised away — the code comment at the keying site asserts the
distinction matters, and no test holds it to that.

All mutations were restored. `pluto-tui/src/driver.rs` ends this phase with
only the new test added and no production line changed.

Use a focused scenario matrix, not a full Cartesian product. Every test must
name the behavior it proves and observe the relevant boundary.

| Scenario | Primary boundary | Required observation |
| --- | --- | --- |
| Full overlay → resize → close | Coordinator + driver | Explicit prepared replay, retained header/tail, no earlier wrong-policy purge |
| Covered idle after deferral | Coordinator with controlled time | No repeated history preparation or replay attempts |
| Resize → filter → regrow → close | Driver, plus coordinator case | Ordered transcript restoration using reconstructed placement |
| Filter → regrow → close without resize | Driver | Original coverage placement preserved; no duplicated rows |
| Repeated resize while blocked | Coordinator | Latest dimensions win; one successful reconstruction when eligible |
| Theme or clear while covered | Coordinator + real state transition | Current content/style request survives deferral and replaces stale work |
| Header plus tail beyond replay cap | Application formatter + coordinator | Header retained outside cap; tail and watermark agree |
| Update after completion | Coordinator + driver | No duplicate replay or stale reconstruction request |
| Output failure during reconstruction | Driver + coordinator | Error propagation; completion state not falsely committed |
| Open → resize → dismiss in tmux | Real process and terminal | Final transcript contract and interactive usability |

Keep assertions for operation traces and terminal content distinct. A final
correct snapshot does not prove that no earlier purge occurred. Conversely, a
correct command count does not prove that the right rows were retained.

The tmux test remains smoke coverage unless it reliably discriminates the
specific mutation it claims to guard. Capture timeout must fail explicitly.
Several identical captures provide a stability heuristic, not an acknowledgment
that scheduled reconstruction completed. Do not encode observed failure rates
or investigation history in the source comment; record those in the PR.

Mutation verification must include:

- The old implicit-driver reconstruction or equivalent wrong-policy routing.
- Resuming with generic suffix truncation instead of application-prepared replay.
- Rearming the timer repeatedly while coverage remains unchanged.
- Recording on the full-height threshold without accounting for reconstruction.
- Clearing rather than re-establishing placement during reconstruction.
- At least one additional mutation derived from a current comparison, loop
  bound, or slice index, independently of the known bug list.

For every mutation, record the failing test and assertion. Restore the code and
run the final gates. Use an isolated copy for mutation experiments if another
agent is editing the worktree. Do not count an unrelated compilation error as
proof that a behavioral regression test discriminates the defect.

## Phase 6 — Measure the new path and complete the gates

**Status (2026-09-30): done.**

`profile_blocked_reflow_workload` is the new workload: a 24-turn transcript in
a twelve-row pane, a model picker that fills it, a resize that schedules the
request, the attempt that blocks, six covered navigations, a minute of
injected time, the close, and an ordinary update after the reconstruction
settles. Time is injected rather than slept through. `bench.rs` and
`benches/` needed no change — the workload measures a coordinator decision,
which is not a layout or compile cost.

It counts **replay preparations, not purges**. A deferred attempt formats the
bounded history and discards it without writing to the terminal, so a backend
counting `ClearVisibleAndScrollback` reports zero for exactly the retry loop
this measures. `ActiveRenderer::reconstruction_entries` is therefore no longer
`#[cfg(test)]`; the profiler is the producer that consumes it.

`a_blocked_request_costs_nothing_until_the_transcript_is_uncovered` asserts
the invariant: `blocked_replays == 0`, `resumed_replays == 1`,
`settled_replays == 0`, and `blocked_payload_bytes > 0` so a workload that
drew nothing cannot pass. Re-arming the deadline in `mark_blocked` fails it on
the first assertion. The first version of this test counted purges and
survived that mutation.

Gates run for this phase, all clean:

```sh
cargo test --workspace                              # 27 targets, 0 failures
PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants
cargo test -p pluto-tui --all-features --all-targets
cargo check -p pluto-cli --all-targets --features bench
cargo clippy -p pluto-cli --all-targets --features bench -- -D warnings
cargo clippy -p pluto-tui --all-targets -- -D warnings
cargo fmt --check
rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src   # no matches
```

No snapshot changed.

The brief this phase was written from follows.

Inspect and update the affected workloads in `pluto-cli/src/ui/profile.rs`,
`pluto-cli/src/ui/bench.rs`, and `pluto-cli/benches/`. The deferred lifecycle is a
new recurring interaction state, so existing independent resize and palette
workloads are not enough by themselves.

Add a representative sequence with a long transcript and a full overlay:
resize, become blocked, navigate while covered, wait under controlled time,
uncover, reconstruct, and perform another ordinary update. Measure history
formatting, emitted bytes, purge/reconstruction counts, and allocations where
the existing profiling facilities support them. Assert the meaningful invariant:
idle blocked time causes zero additional replay preparation, and eligibility
causes one intended reconstruction.

Run the current crate-scoped gates; verify their commands before execution.
At the time of this plan, the relevant commands include:

```sh
cargo test -p pluto-tui --all-features --all-targets
cargo check -p pluto-tui --all-targets
cargo clippy -p pluto-tui --all-targets -- -D warnings
cargo test -p pluto-cli
PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants
cargo check -p pluto-cli --all-targets --features bench
cargo clippy -p pluto-cli --all-targets --features bench -- -D warnings
cargo test -p pluto-cli --test mock_headless
cargo test -p pluto-cli --test tmux_interrupts --test tmux_resize_reflow --test tmux_task_panel --test tmux_plan_handoff -- --nocapture
cargo test --workspace
cargo fmt --check
```

Also run the framework application-coupling check prescribed by
`pluto-tui/AGENTS.md`. Review any snapshot changes individually. Report failed
commands and their output, environmental limitations, and skipped gates rather
than presenting a partial run as clean verification.

## Completion and handoff

Before calling this complete, review every new dependency direction and confirm:

- The runtime chooses replay policy; the framework executes it.
- Ordinary updates cannot perform hidden reconstruction.
- The lifecycle has no competing pending/completed representations.
- Coverage placement is updated at its actual invalidation boundary.
- Coordinator tests traverse the production handoff, including intermediate
  output, and the named mutations fail for the intended reasons.
- Profiling exercises the blocked and resumed paths without periodic replay work.
- Public API documentation states contracts; implementation comments are short
  and explain only constraints a maintainer cannot infer from the code.

Structure commits around coherent, verified changes. Keep the unrelated
`AGENTS.md` comment-guidance update in its own commit. Do not commit another
agent's unfinished changes as part of this work without reconciling ownership.
Commit and PR descriptions should lead with resulting behavior and verification,
not an investigation diary.

Update this plan's status as phases land. Once shipped, move it to
`docs/plans/done/` and record any deliberately deferred work. Update the original
terminal-confidence plan only for work actually completed; do not mark its
conformance or generative-preservation phases complete based on this refactor.

The final handoff should state what changed, which transitions are now enforced,
which tests fail under mutation, which gates ran, and what remains outside the
measured terminal model. Do not declare completion solely because final-state
tests pass.
