# Cross-Feature Behavioral Invariants

## Status

**Proposed backlog.** Future tests only, with no runtime changes or new test
framework. Later domains are not current guarantees. Start with cancellation.

## Goal

Pluto needs tests for contracts that cross feature boundaries. A feature-local
test can describe its branch correctly and still encode the wrong product
behavior when another feature changes the surrounding state. The subagent
change in `a11cd225` added selection-aware Escape routing; a finished selected
child could leave an active root turn uncancelled. The worktree now has a named
regression seed and reducer coverage. This plan makes that contract explicit
and lays out a progressive way to find similar gaps.

Use existing unit tests, `proptest`, the mock HTTP server, and tmux fixtures.
Do not introduce a general state-machine testing framework. Add a small helper
only when a second invariant needs the same independently checked model.

## Current boundaries and proposed work

| Boundary | Current entry point or evidence | Planned work |
| --- | --- | --- |
| UI reducer | `pluto-cli/src/ui/state.rs`: `UiState::reduce` and `reduce_key`; Escape returns `UiEffect` values. | Expand the existing reducer regression into a named contract matrix. Keep effect and state assertions at this real reducer boundary. |
| Rendering and selection | `view::layout` reports `visible_subagents`; `UiState` stores that rendered set. `screen::subagents` determines whether the selected child is live. | Cover state-band visibility and clipped rows as inputs to key routing. Do not infer visibility from a fixture flag. |
| Runtime routing | `pluto-cli/src/runtime/effects.rs` maps `UiEffect::CancelAgent` to `self.runner.cancel()`; `pluto-engine/src/agent/runner/mod.rs` sends `AgentInput::CancelRequested`. | Add or extend a focused route/runner test only if existing coverage does not prove one root cancellation request and its acknowledgement. `event_loop.rs:1453` is an existing queued-chunk draw test, not the production mapping. |
| Engine cancellation | `pluto-engine/src/agent/runner/turn.rs`, `fsm.rs`, and `runner/tests.rs` handle cancellation, tokens, child cleanup, and final events. | Verify actor cancellation and late-event behavior at the runner boundary without duplicating UI keyboard tests. |
| Mock-model process | `pluto-cli/tests/support/mock_llm.rs` and `pluto-cli/tests/mock_headless.rs` use real HTTP, SSE, agent loop, registry, and tools with a scripted server. | Use for provider request, disconnect, transcript, and follow-up assertions when terminal routing is not part of the contract. |
| Real terminal | `pluto-cli/tests/tmux_interrupts.rs` drives actual key translation and process state. | Add one scenario for the combined selected-finished-child plus held-root-request case, which crosses keyboard routing, runtime effects, provider cancellation, and UI recovery. |

The named reducer regression is
`ui::regression_seeds::escape_cancels_root_when_a_finished_child_is_selected`.
`ui::state::tests::escape_targets_only_a_child_whose_selected_row_was_rendered`
covers visible/clipped live children and a finished child. Existing tmux tests
cover provider cancellation and a live selected child during root child-wait;
the held-root request with a finished child selected remains uncovered.

## Pilot contract IDs

Treat these as product contracts. A test name may include the ID, but the ID is
not a new runtime enum or a promise that every contract needs a separate test.

| ID | Contract |
| --- | --- |
| `CANCEL-ROOT-01` | With the composer owning Escape and a busy, not-yet-cancelling root, no selection or a selected non-live child (including `Finished` and `RecoveryPending`) means Escape requests root cancellation. |
| `CANCEL-ROOT-02` | A root cancellation request enters `Cancelling`; the UI remains busy and does not accept a new prompt until the engine acknowledges cancellation. |
| `CANCEL-ROOT-03` | Repeated Escape while the root is already cancelling does not issue another root cancellation effect. Late stream or child events cannot make a cancelled turn appear active again. |
| `CANCEL-ROOT-04` | When the root is idle, Escape does not emit a cancellation effect or start provider work. |
| `CANCEL-CHILD-01` | A selected live child whose cancel affordance was rendered receives child-only cancellation; the root stays active. |
| `CANCEL-CHILD-02` | A selected live child whose cancel affordance is clipped or hidden does not receive cancellation, and Escape does not fall through to cancel the root. |
| `CANCEL-ROUTE-01` | A topmost modal or palette keeps its existing Escape meaning. Approval Escape rejects the displayed approval; it does not cancel the entire root turn. |
| `CANCEL-ROOT-05` | Cancelling the root while a child is active aborts root-owned work and descendants according to engine ownership; a completed child's durable terminal status is not replayed or changed. |

## Deterministic reducer matrix

Drive every reducer row through `UiState::reduce(UiEvent::Key(Key::Esc))` after
creating the state through the same events and selection actions users invoke.
For visibility-sensitive rows, compile/render the real frame at the stated
size before sending Escape. Assert both returned effects and resulting turn,
child, modal, and composer state.

| Root state | Selection and child state | Input surface | Expected result |
| --- | --- | --- | --- |
| Idle | None | Composer | No effect; root stays idle. |
| Idle | Finished child | Composer | No effect; selection does not invent active work. |
| Busy | None | Composer | One `CancelAgent`; root becomes cancelling and stays busy. |
| Busy | Finished: completed | Composer | One `CancelAgent`; completed child remains terminal. |
| Busy | Finished: failed, cancelled, killed, or budget exhausted | Composer | One `CancelAgent`; terminal child status is preserved. |
| Busy | `RecoveryPending` child | Composer | One `CancelAgent`; recovery-pending is non-live and remains recovery-pending. |
| Busy | Live child: `Working`, `WaitingApproval`, `WaitingWriter`, or `Cancelling`; row and cancel affordance rendered | Composer | `CancelSubagents` targets exactly that child; root remains busy and is not cancelling. Cover the already-cancelling child for duplicate-effect behavior. |
| Busy | Live child, row/cancel affordance clipped | Composer | No cancellation effect; neither root nor child is cancelled. |
| Cancelling | None or any finished child | Composer | No second `CancelAgent`; root remains cancelling until acknowledgement. |
| Cancelling | A late child terminal update or provider chunk | Composer | Reconcile the event without returning the root to active/idle early or emitting another cancel. Assert the exact contract against runner/UI event ordering before fixing the expected transcript detail. |
| Busy | Finished child | Palette visible | Escape follows palette behavior; no root cancellation in the same key event. |
| Busy | Finished child | Topmost overlay | Escape follows that overlay's close/selection contract; no root cancellation. |
| Busy | Finished child | Child-session inspection is focused/frontmost | Escape closes inspection or returns to its picker; a later Escape reaches the root composer and cancels the root. |
| Busy | Finished child | Topmost approval | Escape emits the approval rejection effect, not `CancelAgent`; root behavior remains consistent with approval policy. |

The statusline editor also owns Escape while open. Cover it with palette/modal
precedence if it shares this route. Build visibility cases with
`UiState::render_frame` before the key; a preview does not record rendered child
rows. Do not multiply every row by every terminal size when clipping has a
separate targeted case.

## Independent oracle and generated sequences

The oracle must describe expected behavior independently of the implementation
predicate in `reduce_key`. For the initial pilot, build a small test-only model
from observable facts: root phase (`Idle`, `Busy`, `Cancelling`), selected
child state, whether the child cancel row was actually rendered, and topmost
input owner. Its transition table returns the expected abstract command and
root phase. The test compares that result to the effects and state produced by
the real reducer. Do not call `selected_subagent_is_live`, read the reducer's
private visibility vector, or copy its branch structure into the oracle.

Pair metamorphic checks with the deterministic matrix:

1. Start from an active root with no selected child, then add/select a finished
   child. Escape must still produce one root cancellation with equivalent root
   phase transition (`CANCEL-ROOT-01`).
2. Change only a finished child's terminal reason or list position. Root
   cancellation behavior must remain the same.
3. Change only a live child's rendered state from visible to clipped. The
   result must change from child-only cancel to no-op; it must never become a
   root cancel.
4. Change only the topmost input owner from composer to palette, overlay,
   child-session inspection, or approval. The frontmost owner retains Escape;
   after it closes, the next Escape reaches the unchanged selection/root state.

After the explicit rows pass, add constrained generated event sequences using
the repository's existing `proptest` dependency and idioms. Generate only
valid event prefixes: create a root before starting it, spawn before selecting
a child, and render before claiming a row is visible. Keep generated operations
small and shrinkable: root start/finish, child spawn/terminal update, selection
cycle, render size, modal open/close, Escape, and cancellation acknowledgement.
Do not generate arbitrary serialized internals or discard most cases with
`prop_assume!`.

Make non-vacuity observable. Track that each property case actually reaches
its target precondition (active root plus selected finished child, live visible
child, clipped live child, or cancellation in progress). Prefer strategy
construction that guarantees the target state. If a property discovers a
failure, retain a minimized named case in `ui::regression_seeds`; delete a
regression file only when the failure came from a deliberate mutation, per
`pluto-cli/AGENTS.md`.

## Process and provider scenario

Add a focused tmux test in `pluto-cli/tests/tmux_interrupts.rs` with an isolated
workspace and `HOME`, the existing `MockLlm` fixture, and the production Pluto
binary. Its critical ordering is:

1. Use `MockLlm::serving_in_order`. The first root turn calls `delegate` with
   call id `spawn-result-child`; serve its child response once with
   `.when_user_contains_once("<child prompt marker>")`. The next sequential
   root turn calls `subagent_result` in `all` mode with dynamic id
   `{{subagent_id:spawn-result-child}}`. The result tool waits for and collects
   that completed child. Read the assertion ID from the persisted child record.
2. The next sequential root turn holds its response with
   `wait_for_disconnect(60_000)` before the first event. Do not match it to a
   user marker: delegation sent no new user message. Wait for
   `disconnect_hold_started` before confirming the root is busy and the child
   row is finished and selectable.
3. Use `Alt+j` to select the finished child and wait for the selected-child
   state to appear. Send Escape through `TmuxSession::send_escape`, not by
   injecting `Key::Esc` into a test reducer.
4. Assert peer EOF in the held root request's server log
   (`disconnect_hold_ended peer_eof`). A pane becoming idle alone does not
   prove the provider connection closed.
5. Assert the cancellation marker and durable history match current root
   cancellation semantics, root becomes idle, the composer is editable, the
   finished child remains completed, and no completion notice or child request
   is duplicated. Assert request counts and request outlines before and after
   Escape: cancellation adds no request. Then submit a fresh prompt with its
   own `.when_user_contains_once("<fresh prompt marker>")` response and assert
   exactly one new root request and a successful response.

Keep the held response pre-response; it cannot prove partial-output retention.
Existing tests cover retained/streamed text. If more coverage is needed, add a
separate case that emits a unique prefix before holding and asserts it survives
once. Do not combine that assertion with the disconnect oracle.

Use `TIMEOUT`, readiness polling, and diagnostic helpers already present in
`tmux_interrupts.rs`; do not add fixed stabilization sleeps. Timeout failures
must show the last pane capture, mock server log, request outline, stored agent
state, and child record. Do not pick a port in the test; `MockLlm` already binds
port zero and reports the assigned port. Assert external request counts, not
only terminal text.

Use a second Pluto process only for a restart/resume claim. If the pilot asserts
restart behavior, preserve the same isolated `HOME`, launch a second process,
and assert restored transcript and normalized state, no implicit provider or
tool replay, and a working new prompt. Otherwise keep restart out of this
scenario; same-process recovery is not resume coverage.

## Test layers and focused gates

Keep each assertion at the lowest boundary that fully observes its contract.
The UI reducer proves effect selection and state transition, not terminal key
translation or HTTP cancellation. Engine runner tests prove cancellation and
cleanup semantics, not modal precedence. Mock-headless tests prove agent/HTTP
behavior, not the real TUI key route. The tmux pilot joins those boundaries once
because this regression crosses all of them.

For each UI slice, run `cargo test -p pluto-cli interaction_invariants` when
that module lands, then `cargo test -p pluto-cli`. Run
`PROPTEST_CASES=1024 cargo test -p pluto-cli
repaint_invariants` only if the slice changes layout, driver, or scrollback
planning; the new state properties need a bounded deterministic CI profile, not
the repaint sweep's unrelated product. For provider/process behavior run
`cargo test -p pluto-cli --test mock_headless` when that boundary changes and
`cargo test -p pluto-cli --test tmux_interrupts -- --nocapture` for the real
terminal slice. Tmux may skip locally when unavailable, but CI must fail if
tmux is missing. At every phase boundary run `cargo test --workspace` and
`cargo fmt --check`, as required by the repository rules. Inspect
`pluto-cli/src/ui/profile.rs`, `bench.rs`, and `benches/` for input/render
hot-path effects; add a workload only if the production path or recurring
interaction changes.

## Mutation checks

For the root-selection defect, temporarily restore the pre-fix selection branch
that treats any selected finished child as a no-op, then run the named reducer
seed and tmux case. Both must fail at the intended assertion. Restore the code
and verify the diff contains only intended changes. Keep this defect mutation
separate from property testing so a failing seed is not mistaken for a
proptest-discovered issue.

Then derive at least one additional mutation from the actual route, not only
from the known bug list. Candidate source-driven mutations include removing the
`visible_subagents.contains(selected)` guard, changing the live-child test's
branch condition, or changing the `Cancelling` guard so repeated Escape emits
again. Choose a mutation whose failure is specific and observable. The visible
and clipped live-child rows should catch a removed visibility check; the
cancellation-in-progress row should catch repeated dispatch. Record which test
detected each mutation and restore all mutations before review. Do not commit a
`proptest-regressions` file produced only by an intentional mutation.

## Progressive implementation slices

Each slice is independently reviewable and ends at a stop point. Do not expand
the first slice into all cross-feature domains.

| Slice | Scope and prerequisite | Focused evidence and stop point |
| --- | --- | --- |
| 0. Contract inventory | Start with this document and current Escape behavior; no code changes. Confirm IDs against current product behavior and list existing coverage. | Stop when every pilot ID maps to an existing test, a planned test, or a justified exclusion. No generic harness. |
| 1. Deterministic reducer contract | Use existing `UiState`, `UiEvent`, `Key`, and render helpers. Extend named regression coverage for terminal reasons, idle/busy/cancelling, modal precedence, and visible/clipped selection. | Reducer tests assert emitted effect and resulting state. Verify the pre-fix mutation fails these tests. Stop before generated sequences. |
| 2. Small generated UI sequences | Prerequisite: slice 1 oracle and deterministic cases. Add constrained `proptest` strategies using existing dependencies and test helpers. | Independent oracle, guaranteed target preconditions, bounded cases in ordinary CI, reproducible shrink seeds, and one source-derived mutation. Stop if the helper becomes a second reducer implementation. |
| 3. Runtime/runner audit | Prerequisite: contract matrix identifies a gap below UI. Inspect existing `event_loop.rs`, engine runner, and cancellation tests before adding tests. | Add only missing assertions for root `CancelRequested`, acknowledgement, late events, and child cleanup. Stop when runner behavior is independently covered; do not mirror keyboard cases. |
| 4. Held-root tmux regression | Prerequisite: reducer and runner contract pass. Add the exact finished-child-selected, held-root-provider scenario. | Peer EOF evidence, durable and visible state, no extra request, terminal child preserved, fresh prompt succeeds. Add a second process only if resume is asserted. Run the terminal gate and workspace gate. |
| 5. Reusable guidance decision | Prerequisite: pilot succeeds and at least one separate cross-feature case demonstrates the same testing trap. | Decide whether a short root `AGENTS.md` rule meets its stated bar: non-obvious, repeated, specific enough to act on. If so, propose one narrow rule about mapping cross-feature invariants to real boundaries and independently checked expectations. Otherwise keep guidance in this plan. |

Every slice must record its test commands, mutations attempted, exact outcomes,
and known boundary limitations in the review/PR. A slice is not complete because
the model oracle passes; the real boundary test is required whenever the
contract crosses that boundary.

## Follow-on invariant families

Apply the same method only as their implementation work reaches the matching
slice in `docs/plans/done/SKILLS_MCP_AND_REPO_INSTRUCTIONS.md`. These are future
examples, not current accepted contracts.

| Main plan phase | Candidate cross-feature invariant | Independent comparison and likely boundary |
| --- | --- | --- |
| Phase 1: path and request foundation | Adding an authorized external read root must not silently grant write access; requests, schemas, prompt mode, and dispatch membership must describe the same access snapshot. | Compare configured-root read/write behavior and schema membership against the immutable access mode. Exercise the real tool/approval boundary and a mock-model request where provider-visible output matters. |
| Phase 2: instructions and cache | Cache-stable prompt prefix bytes must remain equal when a truly tail-only item changes; missing cache telemetry must not be treated as an explicit zero hit. | Pair structural history mutations with exact serialized provider payload bytes and reported-versus-missing usage fixtures. Keep the reasoning transition as its documented exception. |
| Phases 3–4: skills and explicit access | Loading a skill adds only the requested instruction material; a per-call grant authorizes exactly its mapped targets and does not leak to sibling calls or child actors. | Compare un-loaded versus loaded snapshots, and allowed versus neighboring denied targets using real tool execution and approval resolution. Assert filesystem effects and grants at engine boundary. |
| Phases 5–6: MCP lifecycle | Cancelling a root cancels its in-flight MCP call and prevents a late result from restarting the turn. Session teardown shuts down the owned transport; Escape MUST NOT kill a transport shared by other calls or sessions. | Hold a fixture MCP call, cancel through the relevant frontend, observe call cancellation and no late tool result. Separately test shutdown on session teardown and a multi-session isolation control. |
| Phase 7: project trust and ACP | Persistent approval is scoped to a per-server canonical configuration fingerprint across sessions; a changed config cannot inherit it. The process-only trust flag remains distinct from persisted trust. | Restart a second process against an isolated state directory, mutate the fingerprint, and compare TUI/ACP construction and request boundaries. |

Map each candidate to the main plan's own stop points. Do not add all these
properties to the Escape pilot, and do not claim cache or authorization
behavior is protected until the relevant phase writes and verifies its tests.

## Exit criteria for this plan

The cancellation pilot is complete when `CANCEL-ROOT-01` through
`CANCEL-ROOT-05`, `CANCEL-CHILD-01`, `CANCEL-CHILD-02`, and
`CANCEL-ROUTE-01` have either passing evidence at their required boundaries or
an explicit, reviewed exclusion; the independent oracle and metamorphic pairs
are non-vacuous; both a known-defect and source-derived mutation are detected;
the tmux scenario observes peer EOF and no extra request; focused gates and
workspace/fmt gates pass; and the final diff has been independently reviewed.

Only after the pilot should maintainers decide whether cross-feature invariant
guidance belongs in root `AGENTS.md`. Later families remain separate work
mapped to their implementation phases.
