# Screen decomposition: finish ownership extraction and retire the facade

## Status

**Shipped** in this worktree on 2026-09-07, based on `2c41103`. The refactor
kept the existing UI contracts and moved the implementation through the
composer, modal, selection, turn, transcript, replay, report, refresh, and
task-list owners. The plan's new owner tests and the existing reducer, golden,
repaint, headless, and terminal tests all pass.

Follow-up regression coverage preserves picker activation precedence for
`/agent` and `/model`, makes transcript policy own the reasoning window rules,
and proves startup refresh outcomes stay quiet while explicit refresh outcomes
remain visible.

Raw composer input helpers are private; raw clearing is restricted to the
screen coordinator. Crate-wide edits use the registry-aware operations that
reconcile the palette. This visibility restriction adds no runtime work and
requires no new profiling workload.

Measured result:

| Measure | Result |
| --- | --- |
| `screen.rs` | 170 lines; root contains composition, construction, and borrowed accessors |
| Inline root tests | Removed; coordination tests are in `screen/tests.rs` |
| Production `Screen` methods | 86 across every `impl Screen` block: 16 root, 13 agent, 11 input, 15 modal, 6 selection, 10 session, 14 transcript, 1 turn |
| Direct `Screen` fields | 12, all with named owners or explicit coordination responsibility |
| Owner dependencies on `components`/`view` | None |
| Compatibility barrel / old input façade | Removed; callers use owner APIs and named cross-owner transitions |

The numeric method budget is six above the target. The retained
exceptions are named transitions that protect the transcript boundary
(`cement_live`, `cement_live_prefix`, `clear_transcript`, `expand_latest`,
`expand_tool`, `set_activity_detail`, and `set_workspace_root`) plus the
root-owned `set_auto_approve`; replacing them with unrestricted mutable access
would weaken the invariants the plan preserves. All other remaining methods
sequence two or more owners or are the required borrowed accessors.

The idle turn-clock regression test was mutation-checked: making idle ticks
advance changed the assertion from 7 to 8 and failed; the mutation was
restored before the final gates.

The review regressions were also mutation-checked before landing: restoring
enum completion ahead of picker activation failed both reducer key tests;
removing startup suppression failed the nonempty refresh-report test; changing
the clipping comparison from `>` to `>=` failed the exact-row-budget case.
All three mutations were restored before validation.

The existing production-equivalent benchmark workloads were preserved and
validated: focused Criterion command and renderer samples completed, and the
allocation workload covered the migrated keystroke, palette, statusline,
task, busy, approval, model, resize, replay, and cancellation paths. All
benchmark targets compiled with the `bench` feature. The instruction-count
target was compiled but not run because this change moves ownership and caller
boundaries without changing an instruction-level hot path.

This follows [the shipped decomposition](SCREEN_DECOMPOSITION_AND_COMMENT_DEBT.md).

## Objective and stopping criteria

Make `screen.rs` the smallest useful composition root: state composition,
construction, and a small set of borrowed accessors. Keep explicit coordination
for operations that must change several owners together. Domain algorithms,
content types, rendering policy, replay, and owner-local tests belong elsewhere.

Measure both the file and the object. Moving 180 methods into child `impl Screen`
blocks alone does not satisfy this plan.

| Measure | Current baseline | Completion target |
| --- | --- | --- |
| `screen.rs` physical lines | 5,156 | About 150–250, including comments and module declarations |
| Lines before its main test module | 3,113 | All remaining lines concern composition or narrow access |
| Inline test section | 2,043 lines | No inline test bodies in the root file |
| Methods in its production `impl Screen` | 160 | Constructors and borrowed accessors only in the root |
| Methods in `screen/agent.rs` | 20 | Included in the aggregate limit below |
| Production methods across all `impl Screen` blocks | 180 | At most 80, aiming for 50–65 |
| Direct fields on `Screen` | 18 | Each field has a clear owner or a documented coordination purpose |
| Dependencies from state owners on `components` or `view` | Present | None |
| Long-lived forwarding methods retained solely for old callers | Present | None without a demonstrated compatibility requirement |

Line and method targets are review budgets, not reasons to compress formatting,
erase invariant comments, generate methods with macros, or introduce a generic
event bus. If a target is missed, inventory the remainder and explain why those
operations still require `Screen`. Do not count only the root file and claim
the object is smaller.

No new generic subsystem, plugin interface, provider integration, persistence
format, or crate is needed. The extension points remain the existing typed
commands, UI events/effects, and modal variants. External work remains with
the runtime; the refactor must not add I/O to a state owner.

## Existing boundaries and specific problems

`UiState` owns the model and dispatches `UiEvent`s. Component behaviors handle
local interactions; views read the model. `Screen` sequences changes to
`Transcript`, `Composer`, `Selection`, `ModelRefresh`, `StatuslineState`, and
`ModalStack`. These are useful existing boundaries.

The remaining problems are concrete:

- `screen.rs` declares transcript content and activity types, reasoning
  parsing, expansion policy, layout/status configuration, approval types,
  palette state, prompt blocking, and switch intents before its main impl.
- `restore_entries` and `restore_compact_entries` reconstruct stored history
  into transcript content inside the coordinator.
- `refresh_palette`, initial selection, and completion handling retain the
  palette's algorithms in `Screen`, despite the extracted `Palette` type.
- Simple reads such as token totals, input text, and status-line configuration
  retain forwarding methods that every component calls through `Screen`.
- `screen.rs` imports `reasoning_may_clip` from the transcript component;
  `transcript.rs` imports that component's `is_promoted_call`. State decisions
  therefore depend on the module rendering their result.
- `Transcript` imports its own content vocabulary from `screen`, while
  `Screen` owns `Transcript`. This is a module dependency cycle even though
  Rust accepts it.
- `Selection` owns `model_updated_tick`, which describes turn activity rather
  than the selected model. `ModelRefresh` uses freshness DTOs declared in the
  model picker. Audit both while moving their ownership boundaries.
- `Screen` still declares and initializes a separate `pending_model_switch`;
  the observed operational accesses and test accessor use `Selection`'s field.
  Verify all uses before removing the redundant field during implementation.
- `note_model_refresh`, session announcements, task receipt serialization,
  and `/diff` conversion mix coordination with text/payload construction.

Useful source entry points are
[screen.rs](../../../pluto-cli/src/ui/screen.rs),
[agent transitions](../../../pluto-cli/src/ui/screen/agent.rs),
[transcript](../../../pluto-cli/src/ui/transcript.rs),
[reducer](../../../pluto-cli/src/ui/state.rs),
[command dispatch](../../../pluto-cli/src/ui/command/dispatch.rs), and
[status view](../../../pluto-cli/src/ui/components/status.rs).
Use symbol names to locate code; line numbers will change during extraction.

## Ownership and dependency rules

The stable boundary is application state and its transitions. Engine messages
and reports enter through small conversion functions. Terminal layout, styles,
and wording belong to presentation code. Provider-specific wire formats remain
in their existing engine adapters; this refactor must not deserialize them in
the UI.

State owners receive concrete facts or narrow borrowed inputs. They must not
accept `&Screen`, `&mut Screen`, `ViewEnv`, or callbacks that secretly grant
access to the entire model. Views may borrow owners through `Screen`; owners
must not depend on views. Application policy can use pure `pluto-tui` text and
geometry primitives without importing an application renderer.

Preserve private fields and constructors. Expose `&Transcript`, `&Composer`,
`&Selection`, and equivalent read access where callers need them. Do not expose
an unrestricted mutable transcript or selection to make caller migration easy.
An owner-local mutation can use a restricted accessor only when every operation
it exposes preserves all affected invariants; otherwise use a named transition.
Returned iterators and borrowed data should avoid cloning whole state snapshots
on repaint.

Cross-owner transitions may remain in a few child `impl Screen` modules.
Their role is sequencing, not an excuse to retain the original algorithms.
`UiState` keeps event routing and effect delivery; do not relocate the god
object into `state.rs`, command dispatch, or a new controller object.

### Proposed destinations

Paths below are relative to `pluto-cli/src/ui/`. Add a file only when its
described producer and consumers migrate in the same phase.

| Responsibility | Target owner/location | What remains on `Screen` |
| --- | --- | --- |
| Root composition and defaults | `screen.rs` | Struct, constructors, borrowed accessors |
| Transcript vocabulary | `transcript/content.rs` | No type definitions or compatibility barrel |
| Activity and reasoning state/parsing | `transcript/activity.rs`, `transcript/reasoning.rs` | No headline or chunk algorithms |
| Expansion, clipping, promoted-call decisions | `transcript/policy.rs` | No renderer imports |
| Cement/live/rail/batch invariants | Existing `Transcript` in `transcript.rs` | Sequencing with turn and modal changes |
| Stored-history conversion | `transcript/replay.rs` | At most one replay/install operation |
| Diff, refresh, and session notice construction | `transcript/reports.rs` | Decide when a report is appended |
| Input buffer, recall, steers, prompt block, palette reconciliation | `composer.rs`, private `composer/palette.rs` | Prompt/steer dispatch and cross-owner actions |
| Command availability | `command/availability.rs` | Supply current turn facts |
| Layout and status configuration/editor state | `statusline.rs` | Announce committed changes and return persistence effects |
| Token totals and context ceiling | `token_meter.rs` | Account for usage in event handling |
| Agent/model catalogs and switch handshake | `selection.rs` | Sequence accepted switches with onboarding, session notices, and handoff |
| Refresh provenance and shared freshness DTOs | `model_refresh.rs` | Publish accepted refresh to selection and open picker |
| Approval state/actions/resolution | `modal/approval.rs`, re-exported by `modal.rs` | Sequence approval with live transcript and returned effects |
| Turn phase and activity clocks | `turn.rs` | Coordinate turn boundaries with transcript/composer |
| Task report lifecycle and pending clear | Existing `task_list.rs` | Coordinate settlement with outstanding tools and cement |
| Agent events and turn start/cancel/finish | `screen/agent.rs` | Explicit cross-owner transition methods |
| Composer actions that affect other owners | `screen/input.rs` | Dispatch intents; no palette search/reconciliation |
| Modal opening, approvals, onboarding, handoff | `screen/modal.rs` | Explicit modal/turn/selection sequencing |
| Selection acknowledgements and catalog publication | `screen/selection.rs` | Coordination only; move the existing state type to `ui/selection.rs` |
| Session start, replay installation, announcements | `screen/session.rs` | Coordination only |
| Cross-owner regression tests | `screen/tests/` | Child test modules, no production exposure |

The target keeps `transcript.rs` as the owner, with private children where
appropriate; moving the first thousand lines of `screen.rs` into that root
would simply create a replacement god file. Re-export public transcript types
from their owning module as needed, rather than requiring callers to know its
private file arrangement.

A separate generic `SessionManager`, `ScreenContext`, or `UiServices` is not
justified. A session ID can remain a direct root field. The auto-approval flag
is display state, not engine policy. Give it a read accessor and private field;
do not couple `TokenMeter` or `Selection` to approval merely to lower field count.

## Contracts and failure behavior to preserve

| Boundary | Required behavior |
| --- | --- |
| Cement/live transition | Cement is append-only; IDs remain monotonic; expansion appends a companion and never edits the original |
| Tool batches | Dispatch/result pairing uses call identity; grouping, rail visibility, and flush order stay unchanged |
| Cancellation | `Cancelling` persists until engine acknowledgement; late chunks cannot re-arm prompt submission; partial output remains visible |
| Modal precedence | Renderer and key router both use `ModalStack::top`; approvals outrank overlays regardless of arrival order |
| Input and palette | Every edit, paste, recall, completion, and dismissal preserves reconciliation; dismissed slash input remains a supported state |
| Prompt/steer submission | Blocked prompts are neither dispatched nor recorded; accepted steers retain limits, correlation, and recovery order |
| Selection | Requesting a switch does not change the active value; only a matching acknowledgement commits it; duplicate/mismatched acknowledgements preserve current state and diagnostics |
| Onboarding | Provider setup progresses to required model selection; the first accepted model choice retains its persistence behavior |
| Plan handoff | Implementation follows the accepted agent switch; rejected/queued switches must not dispatch the handoff prematurely |
| Replay | Restore order, newest-block limit, workspace attribution, interrupted outcomes, and header preservation remain unchanged; restoration never starts engine work |
| Refresh | One failed provider does not discard usable outcomes; implicit refresh remains quiet; explicit refresh reports per-provider failures and cache/metadata degradation |
| Task panel | Failed/malformed updates preserve the previous usable report; completed or cleared reports cement once after applicable tool settlement |
| Time | Repaint ticks, reasoning start, last provider activity, refresh wall clock, and exit deadline retain their distinct meanings |
| Errors and secrets | Preserve typed refusals and diagnostics; do not introduce panics, silent defaulting, raw credential output, or full-state logging |

These are preservation contracts, not assertions that every current edge case
is already correct. If extraction exposes a defect, capture it in a separate
behavior-change patch with a failing regression and explicit review. Do not
quietly fix it while presenting a file move as behavior-preserving.

## Implementation phases

### 0. Baseline and caller inventory

1. Re-read root and crate instructions. Record revision, worktree changes,
   physical/production lines, all production `impl Screen` methods, and field
   ownership. Include `screen/agent.rs` and any new impl locations in totals.
2. Inventory each method's callers: views, behaviors, reducer, dispatch,
   runtime/bootstrap, mock bridge, tests, profiling, and benchmarks. Classify
   each as a read, owner-local mutation, cross-owner transition, conversion,
   or obsolete compatibility wrapper.
3. Run the baseline gates below. Record pre-existing failures with exact
   output. A known historical failure is not evidence that today's checkout
   fails or permission to ignore the workspace gate.
4. Inventory the current named regressions and benchmark workloads against
   the contract table. Add only missing boundary coverage. Do not rewrite all
   tests before knowing which owners will consume them.
5. Verify that the duplicate pending-model field has no consumer. Check
   crate exports and repo-wide callers before deciding API compatibility:
   `pluto-cli/src/lib.rs` exposes `ui`, so visibility alone is not proof that
   a method is private implementation detail. Preserve any demonstrated
   supported external API with narrow deprecated shims and count them openly.

Deliverable: a caller migration checklist and reproducible baseline in the
implementation PR. No external API addition is planned; if one becomes needed,
read its actual documentation/source before coding.

### 1. Move vocabulary and remove reverse dependencies

1. Move content, activity, reasoning, rail, and tool-row types to the transcript
   owner. Put headline parsing beside `ReasoningState`, not in a generic utils
   module. Preserve derives, serialized representations where applicable,
   visibility, and all existing invariants.
2. Move paragraph boundary detection and expansion construction beside their
   owner. Group small helpers by the invariant they enforce rather than giving
   every helper a file.
3. Move `reasoning_may_clip` and its exact shared wrapping/window rules into
   `transcript/policy.rs`. Both renderer and expansion selection must use that
   definition, including trailing blank removal, indentation, minimum width,
   and reasoning row budget. Preserve the existing width-free eligibility
   contract; do not make expansion ordinals vary on resize.
4. Move `is_promoted_call` into that policy module. Keep its successful
   mutation/failure/cancellation semantics and use it from both `Transcript`
   and the renderer. Keep the existing leaf `toolview` classifiers where they
   are unless a real cycle requires a narrower shared module; this phase does
   not require rewriting all tool rendering.
5. Move `UiLayout`, `StatusLine`, and `StatusLineConfig` beside status state;
   approval types beside the modal stack; prompt block beside composer; switch
   intents beside selection. Keep rendered refusal wording outside command
   eligibility decisions.
6. Migrate imports in runtime, contracts, components, tests, and tooling. Remove
   temporary `screen` re-exports before calling the phase complete, subject to
   the explicit compatibility audit in phase 0.

Move owner-local tests with their algorithms. Keep tests spanning the real
event path at that path. No golden output should change.

Exit: the transcript and extracted state modules no longer import types from
the `screen` root or functions from a component renderer.

### 2. Extract replay and report construction

1. Move verbose and compact history conversion into `transcript/replay.rs`.
   Inputs are history entries, activity detail, workspace attribution, and
   the existing display limit—not a `Screen` reference.
2. Preserve call lookup across the full history before selecting the visible
   suffix. Taking the newest raw messages first can lose a tool's dispatch or
   split a compact receipt. Preserve current handling of missing dispatches
   and interruptions; document and separately test any desired fallback change.
3. Keep the two replay modes explicit initially. Share identical helpers such
   as outcome conversion where useful; do not force live events and replay
   through the same engine-event loop. Replay must not trigger approvals,
   network work, steers, turn spinners, or model switches.
4. Install reconstructed content through `Transcript`'s append/replay API so
   it remains the sole authority for cement IDs. A `Vec` is justified where
   suffix selection requires materialization; avoid adding intermediate
   cloned histories just to satisfy an abstraction.
5. Move `/diff` conversion, refresh notice construction, agent transition
   text, and session update payload construction into `transcript/reports.rs`.
   Preserve existing synthetic tool payloads and text for this refactor.
   Formatting helpers return content; they never mutate `Screen` or execute
   effects. Refresh state still decides whether an announcement is warranted.
6. Keep session-header existence checks and preservation in `Transcript`.
   `Screen::start_session` only sequences binding the session identity and
   installing its header. Avoid duplicate cached header flags without a
   demonstrated need and an invariant-maintaining API.

Exit: `Screen` contains no history iteration, tool-report JSON construction,
headline parsing, or refresh-outcome formatting loop.

### 3. Retire forwarding reads and finish small owners

1. Relocate the existing token, status, selection, and refresh state modules
   under their owning UI modules. These are moves of real implementations,
   not a new wrapper layer.
2. Add a small set of borrowed owner accessors. Migrate `components/status.rs`
   first: token totals come from the meter, selection from `Selection`, and
   effective draft/configuration from status state. Preserve draft visibility
   while editing and committed configuration when persisting.
3. Migrate transcript, input, palette, and picker readers. Remove superseded
   getters in the same patch. Use a borrowed presentation DTO only when a
   component needs a coherent combination of facts; do not allocate a full
   screen snapshot or invent a second state model.
4. Move refresh snapshot/provenance DTOs out of `model_picker.rs` if they are
   shared state facts. Let the picker consume them. Preserve the distinction
   between refresh results and the active model selection.
5. Remove the verified redundant pending-model field. Encapsulate the
   auto-approval display flag. Do not scatter new setter access through views.
6. Update bootstrap paths without allowing bootstrap setters to become a
   shortcut around acknowledged runtime switches. Keep registry/catalog
   replacement coordinated by the existing `UiState::reload_providers` path.

Exit: simple reads bypass the `Screen` facade, owner state remains private,
and the aggregate method count has measurably fallen.

### 4. Give composer ownership of palette reconciliation

Input text, recall navigation, and slash palette reconciliation form one
invariant. Use `Composer` as their aggregate owner, with a private `Palette`
implementation. This is preferable to leaving every input edit coordinated
through `Screen`, or allowing two independently mutable siblings to drift.

1. Move `PaletteState` and existing `Palette` under composer. Move
   `refresh_palette`, candidate matching, selection preservation/clamping,
   navigation, and completion text edits there.
2. Composer editing APIs take the current injected `CommandRegistry` and the
   narrow eligibility facts they need. Do not store a cloned registry/catalog;
   provider reload must be visible on the next real interaction.
3. Extract command availability into `command/availability.rs`, taking typed
   turn facts and returning the existing `CommandAvailability`. Keep command
   identity classification in one place. Reuse existing descriptor semantics;
   if a closed policy enum is needed, populate it at builtin registration and
   explicitly account for dynamic commands. Do not introduce another set of
   command string comparisons in composer and dispatch.
4. Have completion return a small, exhaustively matched action for actual
   consumers: input changed, invoke a command, or open the relevant editor/
   picker. Reuse `CommandInvocation` and existing modal/effect types wherever
   they fit; do not create a duplicate generic `UiEffect` transport.
5. Keep status editor configuration/draft in `StatuslineState`. Keep its
   cursor and draft reorder atomic through a narrow transition or an explicit
   editor state. Opening/committing/cancelling that editor crosses owners and
   can remain in `screen/input.rs`.
6. Migrate `InputBehavior`, `PaletteBehavior`, `command::dispatch::submit`,
   paste handling, prompt history, mock setup, and profilers together. Remove
   `_with_registry` names once injection is mandatory at the owner boundary.
7. Retire `ScreenTestExt` convenience wrappers as their callers migrate;
   retain only narrowly necessary test setup access. Reducer/key-routing tests
   must still drive the reducer, not substitute a direct composer unit test.

Missing/stale completion descriptors must preserve the existing typed command
error path or return an explicit typed refusal; do not add `expect` to the
extracted API. If exercising this changes current failure behavior, isolate
that correction and regression from the mechanical move.

Exit: `Screen` no longer parses input to reconcile a palette, searches registry
entries, clamps palette indices, or forwards character-by-character edits.
The key handler still reaches the same prompt/steer and command dispatch paths.

### 5. Finish selection, modal, task, and turn transitions

1. Move switch request admission, pending-intent comparison, queue state, and
   commit/reject bookkeeping into `Selection`. Use typed outcomes carrying
   the accepted identity and persistence decision. The owner must not import
   `Screen` or format transcript announcements.
2. Keep `Screen` responsible for sequencing an accepted switch with onboarding
   unblock, session announcement, persistence effect, and pending plan handoff.
   Preserve ordering and the distinction between requested, queued, and active.
3. Move approval selection/navigation/decision mapping into approval state.
   Keep `ModalStack::top` as the single precedence rule. Overlay-local behavior
   stays in existing picker/setup modules; `screen/modal.rs` interprets only
   actions that touch other owners.
4. Make the task-list owner hold its current report and pending-clear state.
   Supply unresolved-tool facts from the coordinator and return an optional
   settled receipt. Preserve exactly-once cementing and existing failure
   handling; do not hide tool settlement inside rendering.
5. Introduce a focused `TurnState` owning `BusyState`, animation/reasoning ticks,
   and last-provider-update tick. Move `model_updated_tick` out of `Selection`.
   Preserve tick saturation/wrapping and whitespace-chunk behavior. Keep wall
   clock freshness with `ModelRefresh` and the exit-confirmation deadline
   separate: they are different clocks and lifecycles.
6. Keep event ordering explicit in `screen/agent.rs`: update the transcript,
   settle relevant task state, advance turn state, then produce applicable
   modal/dispatch consequences in the existing order. Owner-local event
   algorithms move to owners; cross-owner sequencing remains inspectable.
7. Preserve the existing division in which `UiState` handles switch
   acknowledgements and generic `Screen::on_event` handles its assigned events.
   Decide each event's owner once; do not accidentally process a switch twice
   while consolidating entry points. Audit direct mock/profile callers too.

Exit: handshake and local lifecycle rules are owned by their state, and remaining
screen transitions contain only necessary cross-owner sequencing.

### 6. Reduce the root and migrate the remaining tests

1. Place the remaining coordination methods into the named `screen/` modules
   from the ownership table. Keep root construction and borrowed accessors in
   `screen.rs`. Avoid a catch-all `helpers.rs` or `transitions.rs`.
2. Audit every remaining `Screen` method. Delete unused wrappers, consolidate
   genuine duplicate entry points, and narrow visibility. Keep named semantic
   operations where merging them would make invalid states easier to express.
3. Distribute local tests to owners; use `screen/tests/` for coordination tests.
   Preserve named regression seeds, property sweeps, real reducer entry points,
   and process/restart tests. Moving a test can change its snapshot identity:
   retain existing snapshot names/paths where needed and inspect any rename.
4. Update profiler and benchmark callers to the production API. Helpers may
   build fixtures, but an interaction workload must exercise the same injected
   registry and transition path as production.
5. Update `ui/ARCHITECTURE.md` and touched module documentation to describe
   actual ownership. Replace the stale screen header's “everything else is
   here” claim. Preserve comments explaining invariants and remove only those
   invalidated by the move. Do not start a repository-wide comment cleanup.

Exit: root and aggregate budgets are met or explicitly justified, no permanent
compatibility barrel masks the old dependency structure, and documentation
describes the shipped code.

## Verification and mutation plan

Apply the repository's bug-test rules to every new or materially rewritten
regression: reintroduce the defect, observe the intended failure, restore the
code, and run the normal test again. Record the test name, mutation, and failure
in the PR. A surviving mutation requires investigation; it is not a pass.

| Area | Test at the boundary | Representative mutation |
| --- | --- | --- |
| Palette/composer | Real key/paste/recall events through `UiState::reduce`; assert input, visible palette, and emitted effect | Skip reconciliation on history recall |
| Selection/onboarding | Reducer acknowledgement tests plus existing isolated-home restart coverage | Commit the model on request, or remove the matching-identity check |
| Modal priority | Open picker and request approval in both orders; assert rendered modal and actual key effect | Route to the present overlay instead of `top()` |
| Cancellation | Reducer/engine sequence plus real-terminal cancellation/reuse | Let a late chunk replace `Cancelling` with `Busy` |
| Replay | Owner tests for conversion plus process restart/resume | Limit raw history before resolving tool dispatches |
| Transcript | Existing named seeds, goldens, and repaint sweep | Reuse a cement ID or allow a held result to cement twice |
| Task lifecycle | Actual tool-result events through completion/clear | Settle a pending clear before outstanding calls finish |
| Timing | Reasoning/provider events with injected ticks | Refresh provider age on tool result rather than provider activity |

Also select at least one mutation directly from code, independently of the
known-defect list. Examples to evaluate after extraction are changing
`(1..=words.len()).rev()` to exclude the longest command path, changing the
replay suffix bound, or changing the clipping comparison at exactly the row
budget. Assert the corresponding boundary case, including equality and adjacent
values. Do not mutate unrelated files or leave mutation artifacts behind.

### Gates during implementation

Run focused tests for the moved owner and affected reducer/component after each
coherent change. Run `cargo test -p pluto-cli` for each completed phase. Run the
heavy repaint sweep for changes to transcript policy, rendering inputs, layout,
scrollback, or event sequences that can affect frame contents. Never accept a
changed golden solely because its producer moved.

Before landing, run and record:

```sh
cargo fmt --check
cargo test -p pluto-cli
PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants
cargo check -p pluto-cli --all-targets --features bench
cargo clippy -p pluto-cli --all-targets --features bench -- -D warnings
cargo test -p pluto-cli --test mock_headless
cargo test -p pluto-cli --test tmux_interrupts -- --nocapture
cargo test -p pluto-cli --test tmux_resize_reflow -- --nocapture
cargo test --workspace
```

The workspace gate is mandatory because dependency feature unification changes
the shipped build. Per-crate success does not replace it. Terminal tests must
use isolated state/home, readiness polling, and actual process restarts where
persistence is involved. Missing tmux may skip locally only with an explicit
report; it is a hard failure in CI. Report any other skipped gate and its reason.

Changes should remain in `pluto-cli`. If a required shared primitive forces a
`pluto-tui` edit, read its scoped instructions again and run its additional
all-features/all-targets test, check, and clippy gates. In every case preserve
the framework boundary: no `Screen`, `CommandRegistry`, or
`cement_live_separator` references in `pluto-tui/src`.

### Performance checks

`profile.rs`, `bench.rs`, and `benches/{renderers,allocations,commands}.rs` already
cover many affected interactions. Compare representative existing workloads
before and after: keystroke, palette search, paste, prompt history, pending
steers, model picker/refresh, approval, task list, busy phases, compact activity,
large cancellation, and resize/replay. Inspect the actual benchmark entry points
before selecting command filters.

At minimum, compile every bench target and run affected deterministic profiling
tests. Run representative allocation/renderer/command benchmarks when their
paths change. Inspect allocations, registry traversals, and terminal work;
timing alone is noisy. Avoid introducing full-catalog clones, duplicate candidate
searches, or per-frame owned snapshots through the new APIs. Existing workloads
should suffice unless a new recurring path appears; if none are added, explain
why and list the migrated production workloads in the handoff.

## Review and delivery

Use one reviewable commit per coherent owner/caller migration, splitting a phase
if necessary. Each commit must compile and preserve behavior. Conventional
subjects should use `refactor(ui): ...`; bodies record meaningful invariants
and validation, not an investigation diary.

Final acceptance checklist:

- [x] All responsibilities in the ownership table have a concrete home.
- [x] Root is about 150–250 lines; total `Screen` methods are at most 80 or each
  justified exception is documented. Measurements include every impl location.
- [x] Owner-local algorithms and loops are absent from coordination modules.
- [x] State owners do not import `Screen`, application components, or views.
- [x] No generic wrapper/controller has inherited the original god object.
- [x] Views use borrowed owner reads; mutable access cannot bypass cross-owner
  invariants; state fields remain private.
- [x] Temporary forwarding/re-export surfaces are gone, except audited API
  compatibility shims with an explicit retirement policy.
- [x] Tests still cross the boundaries they claim to guard; required mutations
  fail for the intended reason and have been restored.
- [x] Goldens and user-visible behavior are preserved; any intentional defect
  fixes are separately identified and reviewed.
- [x] Required crate/workspace/terminal gates and relevant performance checks
  have recorded outcomes, including exact failures and explained skips.
- [x] Architecture docs and this plan's status match the final implementation.

The deliverable is a smaller object with clear ownership as well as a smaller
file. A reduction in root lines without caller migration and fewer coordinator
methods is an intermediate step, not completion.
