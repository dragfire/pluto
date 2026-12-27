# Subagents design review

## Status and scope

The first eleven rounds below review the design before implementation; their
findings and resolutions are historical. The subagent implementation has since
shipped, and the revision-scoped `Implementation verification history` at the
end records postimplementation validation.

Source and line references in the rounds were checked against the revision
under review. They are historical pointers, not claims about unchanged current
source; use the named symbols to relocate behavior. The plan holds current
implementation contracts. This document holds the design-review history and
revision-scoped verification evidence.

## Product direction changed after round six

Rounds one through six reviewed a design in which subagents were managed by a
`/sub` slash-command family. **That surface was removed.** Subagents are now
coordinated by the parent agent through tools (`delegate`, `subagent_status`,
`subagent_send`, `subagent_result`, `subagent_cancel`); the user sees, inspects,
approves, and interrupts them without typing a command.

The findings below are preserved as written, so `/sub …` appears in them. They
remain accurate records of what was reviewed and why each resolution was chosen,
and **every mechanism they settled survived the pivot** — ownership keyed by
`OperationId`, atomic admission close, `CleanupReport`, the charging contract,
stop-before-drain, the split input predicate, `take`-based single-point
publication, schema-plus-runtime enforcement, shared session grants, UI state
isolation. What changed is who invokes them.

Four resolutions were reshaped rather than preserved, and the plan carries the
current form:

- **6.1's `/sub continue`** is gone. A subagent is still one run, and
  continuation is now simply a new `delegate` call, so `continued_from` was
  dropped rather than kept as speculative schema.
- **1.5's exactly-once report transaction** now guards a bounded *completion
  notice* rather than the report body. Report bodies are returned only in
  explicit tool results: both `delegate { mode: await }` and
  `subagent_result` return outcomes, which reach history through the ordinary
  tool-result path (`runner.rs:2818`). Repeated explicit retrieval is
  intentional; no report body is injected asynchronously.
- **4.1's headless restriction** narrowed from "background" to "detached".
  Agent-facing collection means a nonblocking child's result is retrievable
  within the operation, so only children that outlive the operation are
  undeliverable in a one-turn run.
- **6.7's missing parent controls** are resolved by the five-tool surface.
  `Spawn` is operation-owned and the parent can inspect, message, collect, and
  cancel it. `Detached` remains deferred until selected-row cancellation is
  visible to the user.

See the plan's `Unresolved product decisions` for what the pivot left open.

## Round seven: the pivot's own four findings

The tool surface introduced four claims its mechanisms did not support. Three
were in text carried over from the command-surface design, where they had been
true or untested; one was new.

### 7.1 [P1] `changed_files` promised observation the ledger cannot provide

The plan claimed per-child accuracy including `bash` writes. `ChangeLedger`
(`tools/session_changes.rs:115`) supports neither: it is
`HashMap<WorkspacePath, TrackedFile>` with **no writer identity**,
`record_change` is reached only from `write_file`/`edit_file` so **`bash` never
registers**, the session floor is captured on first change so a chain of
mutations **collapses to one entry**, and new paths past `MAX_TRACKED_PATHS` are
**dropped with a warning**. Sharing the ledger cannot distinguish one child's
edits from another's.

**Resolution.** `TrackedFile` gains `writers: BTreeSet<WriterId>` — a set, not
one writer, because the collapse means a path can legitimately have several.
`record_change` takes the `WriterId` the mutation lock already needs, so there is
one notion of "who is writing". The outcome became a `ChangedFiles` struct
stating its own limits: `tracked`, `shared`, `untracked_writes_possible`
(derived from capability, not observation), and `truncated`.

The earlier sentence claiming `changed_files` "stays accurate regardless,
because the `ChangeLedger` records what was written rather than which tool wrote
it" was exactly backwards and is deleted.

### 7.2 [P1] Messaging still permitted restarting a finished run

The messaging contract accepted a message in `Idle` as a new prompt while the
lifecycle contract said children retire permanently. A supervisor-side finished
check cannot close it: between the actor's terminal boundary and the supervisor
observing retirement, a `send` passes the check and the actor starts a second
operation.

**Resolution.** Child runners run in **one-run mode**, enforced in the actor:
once the first operation reaches a terminal boundary the loop stops accepting
prompts and returns, so no state exists in which a child is alive, finished, and
willing to begin an operation. The exit path drains queued messages and resolves
each as `SubagentFinished` through the single publication point. The
supervisor's check remains as a fast path, not as the guarantee.

### 7.3 [P1] The approval pause had a predicate and no wake

Recomputing `set_active` per parent iteration does nothing while the parent is
asleep in `next_wake`, parked on `input_rx.recv()` under a deadline computed
before it slept. Child approval events travel the rendering channel, which the
event model bars from parent control flow — so with no renderer attached and no
other traffic, nothing wakes the parent and the deadline fires against the
user's deciding time.

**Resolution in round seven.** `AgentInput::SubagentWaitState` on the **input**
channel follows the same reasoning the protocol uses for `LlmCompleted`
carrying `usage` there rather than only on the event channel. Receiving one
wakes the loop so it can reevaluate its deadline and belongs in
`preempts_budget`, not `survives_cleanup`. Round eight corrects the timing
authority: the wake restores liveness, but receipt-time rearming alone cannot
exclude queue latency or handle delayed/out-of-order updates; the per-operation
source-timestamped clock below owns elapsed time.

The predicate also widened: "depended-on" is the **union** of operation-owned
children and children named in a live `subagent_result` waiter, so a working
`Spawn` child outside the waiter keeps the clock running and a waiter on a
detached child can pause it. The test runs with no renderer and no other
traffic — the configuration a rendering-channel implementation fails.

### 7.4 [P2] Workspace grants are not shared, only persisted

The plan said workspace grants were "already store-backed and shared
naturally". `workspace_grants` is a per-runner `RwLock<Vec<PermissionRule>>`
(`agent/runner.rs:329`), loaded once at `run_loop` entry and updated only by its
own writes. Its comment scopes staleness to "another process" — true when one
process meant one runner, false with children. An `AllowWorkspace` grant
approved in a child leaves the root and siblings re-prompting for a command the
user answered permanently.

**Resolution.** Both grant caches move behind one handle per supervised session,
cloned into every child runner, with any runner's write updating the shared
mirror. Cross-process staleness is unchanged and still bounded by
resolution failing closed.

### 7.5 Wording

"Only `subagent_result` returns an outcome" contradicted
`delegate { mode: await }`, which returns one too. The useful guarantee is
**no automatic report-body injection** — every outcome the parent sees is the
result of a tool call it made. Repeated explicit retrieval legitimately
produces repeated tool results.

## Round eight: accounting bounds and lifecycle wording

### 8.1 [P1] The overshoot bound omitted the root runner

The shared ceiling is consulted and charged by the root and each
operation-owned child. The previous bound counted one in-flight request per
child, but the root can also admit a request concurrently with up to
`max_concurrent` children. If all pass admission before any request reports
usage, the operation can overshoot by the reported usage of up to
`max_concurrent + 1` in-flight requests.

**Resolution.** Bound excess by reported usage from at most one already-admitted
request per participating runner: the root plus up to `max_concurrent`
operation-owned children. This is a request-count bound, not a fixed number of
excess tokens; request size is not reserved in advance. Detached children stay
outside the operation ceiling. The plan adds synchronized-admission coverage
for root plus maximum children, no admissions after exhaustion, and root-only
overshoot.

### 8.2 [P1] Approval pauses need a source-owned clock

`PromptTurnBudgetTracker::set_active` transitions `active_since` when called,
and the next `TurnState::next_wake` iteration calls it after an input has been
received. If an approval-state input is delayed in the queue, the receive-time
timestamp includes that queue latency in active time. Replaying child states
from multiple queued messages can overwrite newer state with stale or
out-of-order inputs. An old deadline can also expire during a pause before any
update wakes the parent. The input wake fixes liveness but does not own elapsed
time accounting.

**Resolution.** A private engine-owned activity clock and transition ledger is
the authority for each accepted `OperationId`. Root work, child status,
ownership, and actual waiter-suspension membership update it synchronously at
their source, with aggregate transitions serialized and timestamped under one
lock using Tokio monotonic time. Waiter subscription and the current child-state
snapshot are atomic, so a concurrent transition cannot be missed. It accumulates
the union of root and depended-on child activity once; detached children update
each operation that subscribes through a live waiter. The input-channel wake
carries only an operation-scoped revision to invalidate a snapshot. Both
deadline arming and expiry reread the authority, so delayed, duplicate,
out-of-order, and stale-operation wakes cannot replay state or rebank time. A
closed input receiver does not roll back the source transition. This transient
clock adds no persisted phase or schema migration. The plan covers stale
deadlines across an approval pause, delayed resume work before wake delivery,
sibling overlap, detached waiter subscriptions, child removal, waiter drop, and
no-renderer operation.

### 8.3 Wording: one-run cancellation and pulled report bodies

The plan now distinguishes a normal one-run child exit, which resolves queued
messages as `SubagentFinished`, from messages already rejected by cancellation,
which retain `PromptTurnCancelled` or `PromptTurnTerminated` through the same
resolver. Root multi-turn cancellation still returns the root to `Idle`; a
child's supervisor-supplied seed prompt is its only prompt, and a child
`Faulted` state is terminal. The report-body guarantee is also stated in current
terms: both awaited delegation and `subagent_result` return outcomes, and no
report body is injected asynchronously. These clarify existing contracts and
do not add substantive findings.

## Round nine: phase boundaries, public shapes, and durable outcomes

This round adds ten findings: three P1 and seven P2. The wording clarifications
following them are not counted.

### 9.1 [P1] Session teardown was treated as an operation ending

The ownership table listed four operation endings plus session shutdown, then
claimed all five used `finalize_operation`. Shutdown is session-wide: it stops
detached children too and drains retained mutation supervisors after children
stop. Calling it an operation ending conflated two different owners.

**Resolution.** `finalize_operation` covers normal completion, cancellation,
budget exhaustion, and infrastructure fault. Session teardown separately runs
`shutdown_all`, then `drain_retained`, in both shutdown paths. This also narrows
the earlier resolution in 1.2, which had included shutdown in the operation
hook.

### 9.2 [P1] The store migration version was invented

The plan called the change store schema v7 and implied a separate version
counter. The repository uses SQLx migrations: the existing files are
`00000000000001_initial.sql` and `00000000000002_permission_grants.sql`; there
is no local `schema_meta` counter.

**Resolution.** At the review's base, use the next SQL migration, version 3
(`00000000000003_subagents.sql`). After master added message timestamps as
migration 4, the rebase places subagent persistence at version 5. Events v4 is
a separate event-schema version and does not number store migrations.

### 9.3 [P1] One-run behavior was not scheduled with the actor

The plan described a child as one run, but Phase 1 did not require implementing
that mode in `AgentRunner`. A supervisor finished check alone races: an external
message may arrive after the child reaches a terminal boundary but before the
supervisor observes retirement, and root-style `Idle`/`Faulted` handling could
start another operation.

**Resolution.** Phase 1 implements the child actor boundary: one internal seed
prompt, closed external prompt admission, and exit after the first terminal
boundary. The actor rejects remaining queued messages through the existing
single resolver; the supervisor check is only a fast path. Acceptance coverage
races a send against retirement and asserts no provider request starts for a
second operation.

### 9.4 [P2] Detached notice machinery was placed in Phase 0b

`NoticeId` and the notice-insertion transaction had no Phase 0b caller because
`Detached` is deferred until its selected-row cancel action exists. Keeping the
implementation there would add unused code before the feature that exercises
it.

**Resolution.** Phase 0b may reserve nullable `notice_id` and `notified_at`
columns only. Phase 2 adds `NoticeId` and `insert_completion_notice`, which
atomically inserts the notice and marks it notified, returning
`Delivered | AlreadyDelivered`. This is the durable completion notice for a
Detached child; the Phase 1 cleanup notice for cancelled operation-owned
leftovers is an ordinary user-facing event with no report body.

### 9.5 [P2] Approval status had two names

The actor and UI use `WaitingApproval`, while the clock and one test used
`BlockedOnApproval`. Two spellings for one state invite exhaustive handling to
drift.

**Resolution.** Current contracts, clock predicates, and planned tests use
`WaitingApproval` throughout.

### 9.6 [P2] Tool responses named undefined or underspecified DTOs

The surface referenced `SubagentSnapshot`, `SubagentChoice`, `CancelOutcome`,
and `ResultMode` without defining their outward shape. A vector of bare
`CancelOutcome`s also did not bind each result to one requested child, and the
text did not say whether a failed durable cancellation could still claim
success.

**Resolution.** Define the minimal response structs and closed
`Ready | Any | All` result-mode enum. Preserve optional catalog descriptions;
pair every cancellation outcome with its `SubagentId`; distinguish
`Cancelled`, `Killed`, and `AlreadyFinished`; and return typed persistence
failure instead of a successful cancellation value when durable finalization
fails. Round ten adds per-id failure buckets for batch calls (10.1).

### 9.7 [P2] The depth error had no producer and the live cap lacked a gate test

`DepthExceeded` was unreachable: depth-1 enforcement excludes all five tool
names from the child `ToolFilter`. Conversely, `ConcurrencyLimit` was listed
without a planned test proving rejection happened before constructing or
persisting another child.

**Resolution.** Remove the unreachable error variant. At the real `delegate`
entrypoint, a full live set returns `ConcurrencyLimit { live, max }` before
runner construction, child-session insertion, or provider work.

### 9.8 [P2] Result queries were bounded by live concurrency

Finished children remain retrievable, so result requests can name more ids than
the number of live actors. Reusing `max_concurrent` as the query bound made
collection fail after sequential children retired.

**Resolution.** Bound result ids independently with `MAX_RESULT_IDS = 32`,
validate lengths from one through that value at runtime with a typed error, and
test a query spanning four live and three retired children plus empty and
over-limit input.

### 9.9 [P2] The request bound assumed caller serialization

`SharedTokenCeiling::admits()` and `charge()` coordinate accounting but do not
make a caller wait for its prior provider request. The `root + max_concurrent`
request bound therefore depended on the runner's structural provider loop, a
premise absent from the contract.

**Resolution.** State that each `AgentRunner` awaits and reaps one provider
request before admitting the next. The bound remains a count of reported usage
from at most one admitted/in-flight request per participating runner, not a
reserved token quantity.

### 9.10 [P2] Terminal status lacked an authoritative durable writer

The five `TerminalStatus` values had no complete mapping to runner or
supervisor finalization. In particular, partial output is persisted by the
provider task before it returns; `finalize_interruption` later records missing
cancelled tool results, the interruption, and `Idle`. These are separate writes
from the subagent outcome row. Treating them as one transaction overstated
atomicity, while recording every abnormal cleanup as `finalization_failed`
could overwrite a successfully finalized `Killed` outcome.

**Resolution.** Specify the source for each status: normal runner completion
after the final response is durable (`Completed`); runner
`UserCancellation` finalization (`Cancelled`); bounded abort/drain followed by
supervisor `Killed` interruption finalization (`Killed`); `AgentFault` or
`LlmFailed`/infrastructure finalization (`Failed`); and the runner budget
terminal path with `BudgetExhausted(kind)` and partial results
(`BudgetExhausted`). A tool error returned normally is not necessarily terminal.
If fatal reconciliation fails, preserve recoverable `ExecutingTools` rather
than writing root-recoverable `Faulted`; child one-run mode still exits and boot
reconciliation handles the stale state. Persist the outcome row before a clean
terminal event or retirement. A bounded abort that is durably finalized is
`Killed`, not `finalization_failed`; panic or infrastructure failure is
`Failed`. Surface `Aborted` and `Panicked`, mark only failed or incomplete
durable finalization, and if the store cannot persist that marker, log the
failure and leave the `running` row boot-reconcilable. Never return a clean
terminal result when the outcome commit failed.

### Wording clarifications (not counted)

The former 6.7 product question is resolved by the five tools; current
references use the plan heading `Unresolved product decisions`. The only open
decisions are the session-level token budget and root input convergence, while
`Untracked` (`bash`) writes are allowed. The status band shows `Cancelling`; a
finished child leaves the live band and remains inspectable in the transcript.
`WriteCapability` is classified once from the resolved effective `ToolFilter`
and stored, not inferred from observed writes. Clock activity is true for real
root work or any active dependency; a human-approval pause requires human-blocked
work and no active work. Empty child dependencies during construction or result
I/O are root work, root `AwaitingApproval` can pause with no child dependency,
and a quiescent terminal operation has a stopped clock. The catalog supplies
the model's schema, while runtime returns `UnknownAgent` before spawn for an
unknown name. The expired-message mutation classifies the exhaustive input arm
false rather than removing an arm and causing a compile error.

## Round ten: preserve per-child batch results

This round adds one P2 finding.

### 10.1 [P2] A per-child error discarded successful batch entries

Cancellation exposed one outer error result, while status and collection lacked
per-id failure buckets. An unknown child or persistence error could therefore
turn a mixed batch into a whole-call failure and discard successes already
established for siblings.

**Resolution.** Keep typed errors per ID in cancel, status, and result sets;
reserve outer errors for invalid whole-call arguments, a host unavailable
before processing, or omitted-id status enumeration failure before any IDs are
known. Continue valid sibling work, and project each per-id error into JSON
code/message data inside `Ok(ToolOutput)`. Collection partitions each distinct
ID into `finished`, `pending`, or `failed`; failed lookups are never wait
dependencies, and timeout preserves established buckets. The plan adds
mixed-batch acceptance coverage, including whole-call preflight failures and
the mutation that restores fail-fast handling.

## Round eleven: own finalization and bound restored results

This round adds four findings (two P1 and two P2).

### 11.1 [P1] A bounded drain could release a child with writes still running

`MutationSupervisor::settle_within` (`pluto-engine/src/tools/context.rs:379`)
can return `StillRunning` and reopens its tracker; it cannot abort a blocking
closure. Treating that response as a
completed abort could publish an outcome before the write settles, miss the
final changed-file state, and release the child's concurrency slot while work
continues.

**Resolution.** Return typed nonterminal `CleanupIncomplete`/`Incomplete` state
at the fixed stop-plus-drain deadline. Keep admission closed and retain the
child, contexts, and finalizer in the supervisor; keep it `Cancelling` and
occupying its slot. The same owner waits for tracked work to settle, then
finalizes and publishes once. Root operation and both shutdown paths report the
incomplete state honestly; the quiescence guarantee is limited to tracked
mutations.

### 11.2 [P1] Terminal causes could run competing writers

Completion, cancellation, operation cleanup, budget/fault handling, and
shutdown could each own join, history, and subagent-row writes. Idempotent
`finalize_interruption` (`pluto-engine/src/store/sqlite.rs:435`) records do
not arbitrate the separate terminal outcome row or its event.

**Resolution.** Atomically claim one retained supervisor-owned finalizer per
child. Child actors propose terminal status and partial output; every cause
subscribes to the same owner. It performs bounded stop/drain, terminal history,
conditional outcome commit, and one publication claim. Dropping a waiter does
not drop the owner; a committed outcome is immutable, and event delivery failure
does not rerun finalization.

### 11.3 [P2] Delegate transcript rows lacked durable occurrence identity

The existing history save path (`pluto-engine/src/store/sqlite.rs:309`)
returns no stored row ID, so the design did not associate a child with the exact
assistant message and tool call that spawned it. A call ID can be reused in a
later message, and matching
by prompt, agent, or title can confuse concurrent identical calls; an awaited
tool result may not contain the child ID after a crash.

**Resolution.** Persist the issuing `StoredMessageId` and `ToolCallId` on the
child row with a unique parent-session occurrence key before starting the
runner. Propagate immutable per-call metadata through dispatch, validate the
stored assistant call, and restore transcript nesting by the full occurrence
tuple.

### 11.4 [P2] Status and outcome responses had no complete size bound

Only the summary had a bound. Status returned the full outcome, and an
unbounded session listing could materialize every retired child; large
verification, unresolved, or path inventories could still produce oversized
tool and event payloads.

**Resolution.** Return terminal status without report bodies and paginate status
with a bounded keyset query, page, entry, and response size. Bound the complete
compact serialized outcome, including escaped text and truncation metadata;
omit whole canonical paths, mark every omission, and reuse the same projection
for delegate, result, and terminal events. Keep the full report in the child
transcript.

## Why this exists

Forty-four substantive findings across eleven rounds: 23 P1 and 21 P2. Most
were the same
failure mode:
**a guarantee written wider than its mechanism supported.** Not missing code —
missing *authority*. In each case the design named a property it wanted
("cancellation applies unchanged", "fan-out cannot escape the cap", "delivered
exactly once", "every message is answered") and the mechanism underneath could
not deliver it.

The recurring shapes, worth checking any future design against:

1. **A notification mistaken for a gate.** Sending someone a number does not
   stop the thing producing it. Findings 2.2 and 3.1.
2. **Bookkeeping owned by the thing that dies.** State held by an actor cannot
   answer for that actor's forced termination. Findings 3.2 and 2.1.
3. **Serialization mistaken for conflict detection.** A lock that makes two
   writes sequential does not make the second one notice the first. Finding 1.3.
4. **Two writes where the guarantee needs one.** Any non-transactional pair has
   a crash window, and which way it fails depends on the order. Finding 1.5.
5. **An allowlist that fails closed and silent.** `matches!` falling through to
   `false` means a new variant compiles and is dropped. Finding 2.5.
6. **One predicate answering two questions.** Two call sites agreeing for every
   existing variant hides the fact that they are asking different things;
   the next variant needs opposite answers. Finding 4.2.
7. **A second implementation of the same lifecycle.** Wiring the primary path
   leaves the parallel one silently unwired. Finding 4.1 — and the two
   shutdown paths that caused it are still two.
8. **A declaration mistaken for a constraint.** A published schema, an
   advertised capability, a documented contract: none of them is a check. Every
   one needs a runtime twin at the boundary that actually executes. Finding
   5.1.
9. **A partition mistaken for mutual exclusion.** Assigning each scenario one
   owner does not stop two owners acting, because the scenarios overlap in
   time. Exactly-once needs a single atomic claim, not a tidy table. Finding
   5.2.

For rounds one through eight, the five exceptions cluster: 1.7 and 6.4 were
phase-ordering errors, 4.1 was integration, and 6.1 and 6.5 were unspecified
policy rather than overclaimed guarantee. Round nine adds ten findings about
contracts, phase placement, and terminal durability that the live plan needed
to state explicitly. Round ten adds one batch-result preservation finding;
round eleven adds four lifecycle, occurrence, and bounds findings.

Round six also showed that experience requirements are not a separate,
later concern: two of six carried mechanism consequences
(structured outcomes sourced from the `ChangeLedger`, and session grants shared
across children), and would have been expensive to retrofit after Phase 1.

## Round one

### 1.1 [P1] Sharing `MutationSupervisor` breaks cancellation isolation

The child-context table shared `MutationSupervisor`, reasoning that shutdown
must be able to drain a child's blocking commit.

`MutationSupervisor::drain` (`tools/context.rs:383`) cancels its shared
`CancellationToken`, closes its `TaskTracker`, and waits for every tracked
write. With one supervisor across the session, cancelling one child cancels the
parent's and every sibling's in-flight mutations, and cancelling the parent
reaches background children — which mode-scoped cancellation exists to avoid.

**Resolution.** Per-runner supervisors; each child's context gets a fresh one.
The shutdown requirement was real and the mechanism was wrong; session-wide
stopping was redesigned again in round two (2.3).

### 1.2 [P1] Ordinary tool cancellation cannot finalize children

The plan claimed cancellation "applies unchanged, because from the parent's side
nothing new has happened". `halt_background_work` (`agent/runner.rs:2982`) calls
`handle.abort()` on every tool task. Aborting the `delegate` task drops the
future awaiting the child; the supervisor-owned child keeps running, writing,
and spending. A dropped future cannot perform async cleanup, so this can never
ride on the tool's `Drop`.

**Resolution.** An explicit `SubagentCleanup` hook called from one
`finalize_operation` helper on every operation-ending path — cancellation,
budget exhaustion, infrastructure fault, shutdown. The FSM states stay; the
cleanup behavior changes. Round nine narrows the current contract: only the
four operation endings use `finalize_operation`; session shutdown is separate
teardown through `shutdown_all` followed by `drain_retained`.

### 1.3 [P1] Serialized writes are not conflict-free

"Conflicts are enforced" overstated what the locks do.
`check_expected_digest_preflight` (`tools/fs/mod.rs:359`) returns `Ok(())`
immediately when `expected_sha256` is absent, and `WriteMode::Overwrite` is
`#[default]`. A default overwrite of an existing file performs no revision check
at all: the mutation lock serializes two such writes perfectly and both
succeed, the second silently replacing the first.

`edit_file` has a real freshness gate; `write_file` overwrite does not. **This
is a latent lost-update bug in the single-agent product today**, not a subagent
one — concurrent children only make it easy to reach. It became Phase 0a,
shippable independently, with a test that fails against current code.

A second half: the plan proposed withholding `bash` from "write-enabled"
children, which had the classification backwards. A child holding *only* `bash`
needs no filesystem tool to clobber a shared file.

**Resolution.** Required revision check for existing-file overwrite;
`WriteCapability` classified once from the resolved `ToolFilter`, with
`Untracked` reached by `bash` alone.

### 1.4 [P1] Child token accounting had no enforcement path

"Fan-out cannot escape the parent's `max_total_tokens`" was vacuous twice over:
`AgentInput::ToolCompleted { id, result }` carries no usage, and folding totals
in only at child completion lets a child make arbitrarily many requests first.
`max_total_tokens` is also `Option` defaulting to `None`, so there is usually no
cap to escape.

**Resolution.** Incremental reporting on the input channel, cancel-on-exhaustion
through `finalize_operation`, and a stated overshoot bound — itself found
unenforced in round two (2.2) and again incompletely specified in round three
(3.1). The absent default cap remains an explicit limitation.

### 1.5 [P2] `delivered_at` alone cannot give exactly-once delivery

Inserting a background report into the parent's history and marking it delivered
are two writes. A crash between them loses the report or duplicates it depending
on the order: marking first loses it, inserting first duplicates it.

**Resolution.** A stable `ReportId` and one-transaction
`History::deliver_subagent_report`, mirroring `finalize_interruption`'s existing
shape, returning `Delivered | AlreadyDelivered` so a retry after an ambiguous
failure is idempotent rather than a guess.

### 1.6 [P2] Supervisor-side message routing races

The supervisor was to observe the child's phase and then send `Steer` or
`Prompt`. The child can go idle after the observation and before the steer is
processed, and `protocol.rs` is explicit that a `Prompt` arriving in a
non-`Idle`, non-`Faulted` state "is dropped+logged" — so a user's `/sub send`
would silently vanish.

**Resolution.** One `AgentInput::Message`, with the route chosen inside the
child actor, which is the only thing that knows its own phase without racing.
Found insufficient on its own in round two (2.5) and round three (3.2).

### 1.7 [P2] Approval was phased after the delegation that needs it

Children were exposed in Phase 1 with their approval queue in Phase 2 and
adapter handling in Phase 3. A child can request host approval on its first tool
batch, so that ordering ships a window where a child's host-bound call has
nowhere to go.

**Resolution.** Routing, queueing, withdrawal of a dead child's pending request,
and a typed `DelegationSupport` gate all land in the first phase that registers
`delegate`. ACP is `Unavailable` until its mapping exists, rather than silently
handed children it cannot ask about.

## Round two

### 2.1 [P1] Spawn registration raced cancellation

Operation ownership was accumulated in the parent's `TurnState` from an
`AgentInput::SubagentSpawned` notification. `drain_prompt_turn_inputs`
(`agent/runner.rs:2940`) drops every input absent from the `preempts_budget`
allowlist during cleanup — so that notification is discarded exactly when
cleanup needs it, and the child it announced escapes. A child created between
the supervisor's registration and the parent consuming the notification escaped
for the same reason. Tool tasks also remained running while cleanup snapshotted
the owned set, so one could spawn past the snapshot.

**Resolution.** Ownership is authoritative in the supervisor, keyed by an
`OperationId` the parent mints per accepted prompt. `SubagentSpawned` was
removed entirely — a net simplification. Admission closes atomically under the
same lock that returns the child set, and it closes *before* the tool halt.

A latent bug fell out of the id: usage from a cancelled operation's child can no
longer fold into the next operation's budget.

### 2.2 [P1] The overshoot bound was unenforced

The bound of "limit plus one request per child" did not follow from the fold:
nothing in a usage notification stops a child starting its next request, so a
fast child can complete several while the parent is behind on its inbox. The
latency is scheduling-dependent and unbounded in principle.

**Resolution.** `SharedTokenCeiling`, consulted by each child before each
request. The number is unchanged; it is now enforced at the point of use. Its
*charging* side was still unspecified — see 3.1.

### 2.3 [P1] Shutdown drained background children without stopping them

`finalize_operation` deliberately skips background children, and shutdown is not
an operation boundary. Draining a background child's mutations does not stop its
provider requests, its shell processes, or writes it has yet to start — and
`drain` reopens its tracker and installs a fresh token on the way out
(`tools/context.rs:396-405`), specifically so later mutations are still tracked.
Draining a running actor waits for the writes in flight and then lets it queue
more.

**Resolution.** `shutdown_all` — close admission globally, stop and join every
child in both modes with bounded escalation — and only then `drain_retained`.

### 2.4 [P2] Cleanup could not report failed finalization

`cancel_and_join` returned `()` while its contract promised durable child
finalization: a guarantee with no way to observe its own breach. A child can
fail to persist, and an aborted actor can panic.

**Resolution.** A typed `CleanupReport` with per-child outcomes. The parent does
not block its own finalization on a child's store failure — that would wedge the
session on a transient database error — but every non-`Finalized` outcome is
surfaced and recorded as `finalization_failed` so boot reconciliation distrusts
it. The parent may proceed; it may never *claim* a clean cleanup it did not get.

### 2.5 [P2] Actor-side routing does not cover the drop paths

Reaching the routing code is not guaranteed. `preempts_budget`
(`agent/runner.rs:2921`) is an allowlist, and two paths drop anything absent
from it: `next_wake` converts a non-preempting input to `Wake::Deadline` after
it has already been `recv`'d, and `drain_prompt_turn_inputs` discards
non-preempting queued inputs during cleanup. `Steer(_)` is on the list; a new
`Message(_)` would not be — and because `preempts_budget` is a `matches!`
falling through to `false`, adding the variant compiles silently and loses
messages.

**Resolution.** `Message(_)` added to `preempts_budget` and preserved into
`deferred`. An actor exit sweep was also specified, and was itself wrong — see
3.2.

### 2.6 Test correction

A delivery test asserted `AlreadyDelivered` on the first retry after a crash
*before* the transaction commits. Nothing was written in that case, so the retry
must return `Delivered`. `AlreadyDelivered` applies only after a successful
commit, including one whose acknowledgement was lost.

## Round three

### 3.1 [P1] The shared ceiling specified reads, not charging

`SharedTokenCeiling` defined the admission check but left the update point open.
Charging it through the forwarder or the parent's inbox preserves exactly the
scheduling race 2.2 was raised to close.

**Resolution.** A defined charging contract: the completing runner charges the
counter synchronously at request completion, in its own task, before it can
admit another request. Root and operation-owned children charge the *same*
counter. The parent's `SubagentUsage` fold is reporting-only and must not charge
again, or spend is double counted.

The bound is also qualified for providers that omit usage: nothing is charged
for such a request, the existing `BudgetWarning::TokenUsageUnavailable` says so,
and the ceiling is best-effort for that provider rather than a guarantee.

### 3.2 [P2] An actor exit sweep cannot answer for forced termination

The "every `MessageId` is answered" guarantee was to be met by a sweep at actor
exit. `/sub kill` aborts the loop handle, dropping its future without running
the sweep; a panic does the same. The bookkeeping was owned by the thing whose
death it was supposed to report.

**Resolution.** Unanswered message requests live under **supervisor**
ownership, registered *before* the request is enqueued to the child, and
resolved exactly once by either the actor's acknowledgement or supervisor
rejection on termination. The actor exit sweep is dropped as the wrong
mechanism rather than kept as a second one. The 2.5 changes to
`preempts_budget` and `drain_prompt_turn_inputs` remain necessary — without
them a *live* child silently never answers until it dies.

## Round four

### 4.1 [P1] Headless shutdown was never wired

The supervisor stop-and-drain sequence was wired into
`RuntimeSession::shutdown`, but `pluto run` does not use `RuntimeSession`.
`shutdown_actor` (`pluto-cli/src/runtime/headless.rs:570`) is a second, parallel
implementation that stops the root actor and settles only the root's mutations.
Phase 1 enables headless delegation, so this shipped a path where children
outlive the process with no bounded stop and no drain.

**Resolution.** The same three steps, in the same order, in `shutdown_actor`,
with per-child `CleanupReport` outcomes logged since headless has no
`ShutdownReport` to carry them. Tests for normal completion, cancellation, and
infrastructure failure — the last being the path that bypasses an operation end
and therefore depends on `shutdown_actor` rather than `finalize_operation`.

A related question the finding forced: background delegation's report is held
for *the user's next prompt*, and `pluto run` has no next prompt, so the mode is
structurally undeliverable there. The `mode` property is withheld from the tool
schema in headless, following the depth-1 precedent, rather than accepted and
silently coerced.

The duplication is pre-existing: two shutdown implementations is how this gap
arose, and a third frontend would repeat it. Noted in the plan, out of scope.

### 4.2 [P2] Cancellation could reject a message that then executed

Two halves of the design disagreed. The actor preserved `Message` into
`deferred` across cleanup (from 2.5), while the supervisor registry rejected
outstanding messages on cancel (from 3.2). Cancellation is **not** termination —
`CancelRequested` returns the actor to `Idle` and it keeps running — so the
preserved input was consumed on the next iteration and, now in `Idle`, routed as
a fresh **prompt**. The message was both reported rejected and executed.

The root cause was structural. `preempts_budget` is consulted at two call sites
asking different questions: "does this outrank an expired deadline?"
(`next_wake`) and "does this survive cleanup?" (`drain_prompt_turn_inputs`). For
`Message` the answers are opposite — yes to the first, or it is silently
swallowed; no to the second, or a cancelled message executes. The two coincide
for every existing variant, which is why the conflation was invisible.

**Resolution.** Split into `preempts_budget` and `survives_cleanup`. Policy
chosen explicitly: **cancel wins** — a user who sends a message and then cancels
wants the child stopped, not resurrected by its backlog. `Message` therefore
does not survive cleanup, but is not silently dropped either:
`drain_prompt_turn_inputs` emits `PromptTurnCancelled` or
`PromptTurnTerminated` before discarding. The registry's rejection narrows to
**forced termination only**, where no actor code can run, giving exactly one
resolver per scenario.

## Round five

### 5.1 [P1] Schema withholding is not enforcement

Headless background mode was restricted by omitting `mode` from the published
tool schema. `ToolRegistry::execute_call` (`tools/mod.rs:402`) passes
`&call.args` straight to `tool.execute`; nothing validates arguments against the
schema the registry advertised. `DelegateArgs::mode` is `#[serde(default)]`, so
`{"mode":"background"}` deserializes regardless of what was published, and a
model that saw the field elsewhere, a replayed transcript, or a crafted call all
reach the same code.

**Resolution.** A `DelegationCapability` carried by the tool, with the
background dimension checked before spawning and returning
`SubagentError::BackgroundUnavailable`. Both layers ship: the schema omission
keeps the model from asking, the check keeps the answer honest when it asks
anyway. Tested through `execute_call` with literal background arguments, since
asserting on the schema cannot catch this.

**Generalized.** Schema restriction needs a runtime twin, always. Checked
against the one other schema-withholding claim in the plan: depth-1 survives
because `delegate` is excluded from the child's `ToolFilter`, which `run_loop`
enforces independently. `mode` had no equivalent because it is a field inside an
*allowed* tool's arguments rather than a tool name.

### 5.2 [P2] The resolver partition did not give exactly-once resolution

The resolver table assigned each scenario one owner, which was mistaken for the
correctness argument. Scenarios overlap during escalation: the actor enqueues a
rejection on its event channel, `/sub kill` aborts the actor before the
forwarder drains it, the supervisor finds the entry still pending and rejects
it, and then the forwarder delivers the actor's rejection. One `MessageId`, two
published results.

**Resolution.** Exactly-once became a property of the registry rather than the
table. Every outcome funnels through `PendingMessages::take`, and only the caller
that successfully removed the entry publishes. The forwarder calls
`resolve` instead of emitting the actor's acknowledgement directly, so the
actor's ack is an internal signal and the supervisor owns publication. The table
remains, demoted to attribution.

## Round six

Round six is where the findings stop being purely mechanical. Five gaps plus
six experience requirements, two of which turned out to have mechanism
consequences rather than being presentation.

### 6.1 [P1] Child lifecycle was undefined

`/sub show` accepted only live ordinals while `/sub send` could prompt an idle
child, against persistence that gives each row one outcome and one `report_id`.
Nothing said whether a child was one run or a reusable conversation.

**Resolution.** One run. Actors retire on terminal outcome; transcripts and rows
persist; `/sub show` spans finished children; ordinals are monotonic per root
session and never reused, derived from stored rows so they survive a restart;
continuation is explicit via `/sub continue`, which creates a new subagent with
`continued_from` set. A reusable conversation would need N outcomes per row —
a runs table, and a different feature.

### 6.2 [P1] Approval waiting charged the wrong budget

`TurnState::next_wake` (`agent/runner.rs:193`) derives the active clock from the
phase alone. A child in `AwaitingApproval` pauses its own clock while its parent
sits in `ExecutingTools` and keeps counting, so time spent reviewing a child's
command is charged to the parent and can exhaust `max_active_secs`.

Verified narrower than first feared: the silence watchdog is armed only inside
the stream loop (`runner.rs:2553`), so it does not run during tool execution.
With a 4h default this is real but infrequent.

**Resolution.** The predicate becomes "is anything actually working" — the
parent pauses only when **all** outstanding work is approval-blocked, and keeps
counting when a sibling child or an ordinary tool is working. Both directions
are tested, since pausing whenever *any* call is blocked is the mirror defect.

### 6.3 [P1] "The existing renderers work unchanged" conflated two things

The claim was true of the pure renderers and false of the event handler.
`Screen::on_event` (`pluto-cli/src/ui/screen/agent.rs:42`) mutates root state in
four places: `tokens.record_usage` moves the root context meter,
`modals.set_approval` replaces the single-slot root approval modal,
`on_prompt_turn_complete` unlocks the composer, and `update_plan` results
replace the root task list.

**Resolution.** A `SubagentView` per child owning status, title, rows, plan,
token totals, ring, and approvals. Child events never reach `Screen::on_event`.
Tool rows key on `(SubagentId, ToolCallId)`, since provider ids are not unique
across runners. Child tokens are spend and do not touch the root context meter,
which reports window occupancy.

### 6.4 [P2] Phase 1 started background children with no way to see or stop them

`/sub list`, `show`, and `cancel` were in Phase 2 while Phase 1 enabled
background mode — and Esc deliberately leaves background children running, so
`/quit` was the documented control.

**Resolution.** Those three move to Phase 1, with tmux cases for child approval
routing and cancellation. `follow`, `send`, `continue`, `kill`, and `spawn` stay
in Phase 2.

### 6.5 [P2] Report overflow and retention were unspecified

A bounded queue had no full-queue policy, and `max_concurrent = 4` bounds
concurrency rather than accumulation — a long session retires many sequential
background children.

**Resolution.** The store is authoritative and the queue is a cache: a child's
finalization writes its row and returns, delivery drains pending rows, and
losing the queue to a restart costs nothing. A full queue defers rather than
dropping, and never blocks finalization. `MAX_REPORTS_PER_BOUNDARY`,
`MAX_REPORT_BYTES` with visible truncation pointing at `/sub show`, and
`MAX_RING_BYTES` oldest-first with the drop visible.

### 6.6 Experience requirements with mechanism consequences

Four were presentation and became requirements as written: titles beside
ordinals, distinguishable waiting states (`Working` / `WaitingApproval` /
`WaitingWriter { holder }`), Esc-safe follow navigation with a
recipient-labelled composer, and separated spend totals that do not merge into
root context occupancy.

Two were not presentation:

- **Structured completion reports.** `SubagentOutcome` carries status, summary,
  `changed_files`, `verification`, and `unresolved`. `changed_files` comes from
  the shared `ChangeLedger`, so it is observed rather than claimed;
  `verification` says what was run and is explicitly not treated as proof.
  Partial results survive cancellation.
- **Approval scope is a mechanism change.** `AgentRunner::session_grants` is per
  runner, so an `AllowSession` grant on a child would cover that child only and
  the next child would ask again — while the user believed they had answered for
  the session. The user's "this session" means the Pluto session, so session
  grants are shared across the root and all its children behind one `Arc`.

### 6.7 Open product question raised at the time

The `SubagentHost` port exposes `spawn` and `await_result` only, so a parent
model that launches a background child cannot observe or stop it. Recorded as
unresolved product decision 3 at that review, with two coherent answers —
document it as user-managed, or restrict the model to `await` and make
background a user action. The later five-tool surface resolves this: `Spawn`
remains operation-owned and the parent can inspect, collect, message, and cancel
through the tools. `Detached` remains deferred until selected-row cancellation
is visible to the user.

## Accepted as resolved

Round three confirmed the operation-ownership model (2.1), the
stop-before-drain ordering (2.3), and the delivery retry correction (2.6).
Round four confirmed the charging contract (3.1) and the supervisor-owned
registry (3.2), subject to 4.2's narrowing.

## Unresolved product decisions

These are the only current open decisions; implementation contracts are in the
plan's `Unresolved product decisions` section. The settled allowance for
`Untracked` (`bash`) write capability is recorded in the plan, not left open.

- **A session-level token budget.** Out of scope by decision. Two limitations
  point at it: if `Detached` ships later, those children have no operation to
  charge, and `max_total_tokens` defaults to `None`, so token-ceiling
  enforcement is inactive until configured. The existing model-request,
  active-time, no-progress, and model-silence limits remain in force.
- **Root input convergence.** Whether the root runner's `prompt`/`steer` path
  should use actor-side message routing remains out of scope. This plan does not
  migrate the root input path.

## Implementation verification history

This section records postimplementation evidence by source revision. Results
belong only to the named revision; later documentation edits do not imply that
gates were rerun. The current contracts remain in the [shipped plan](../plans/done/SUBAGENTS.md).

### `ddc673e` — completed-compaction evidence

The real headless fixture completes and checkpoints one cheap summary, resumes
primary work, then stops on a second over-budget summary before another
checkpoint or primary request. It observes two `context_compacting` events,
one `context_compacted` event, primary requests between summaries, and usage
that includes the first summary. The updated test derives request and token
totals from captured provider traffic and requires the over-budget summary to
be the final request.

The focused regression and mock-headless suite passed (32/32). Suppressing the
successful `ContextCompacted` event was caught by the expected count (zero
observed instead of one). Doubling the summary source-request increment was
caught by usage accounting (29 reported requests instead of 27 captured).
Both source mutations were restored before verification. Workspace formatting,
diff checks, all-target Clippy with benchmarks and warnings denied, and locked
workspace tests passed. Counts were engine library 770 passed with 2
preexisting ignored, engine FSM integration 98, CLI library 789 passed with 1
preexisting ignored, mock HTTP 32, ACP 14, TUI suites 167 and 61, and five tmux
suites with 25, 5, 12, 5, and 17 tests. The 1,024-case repaint escalation and
profiling workloads were not rerun because this revision changed only a test
and documentation; benchmark targets compiled under Clippy.

### `f11dcac` — result timeout and tool descriptions

This earlier revision validated supplied result timeouts in every mode: valid
`ready` values were ignored, waiting modes forwarded bounded values, and
out-of-range values failed before host collection. The registry tests caught
restoring Ready's validation bypass and changing the inclusive maximum
comparison from `>` to `>=`.

Its mock-headless regression checked the post-summary stop and source-request
count, but its only summary exceeded the cap and returned before checkpoint
persistence. The post-summary-stop mutation was caught when a primary request
reached the provider after the summary; removing the summary source-request
increment reported 8 round trips against 9 captured requests. Removing only
auxiliary tracker usage did not fail because the independent shared token
ceiling still stopped the run. These are results for the earlier fixture, not
mutations rerun against the completed-compaction fixture above. An initial
workspace attempt found a fixed request-count assertion expecting 9 while the
process observed 8 after expanded descriptors caused an earlier summary; the
regression was then changed to use ordered provider traffic and observed usage.

Formatting, diff checks, workspace all-target Clippy with benchmarks, locked
workspace tests, and the 32-test mock-headless suite passed at that revision.
The workspace counts were engine library 770 passed with 2 preexisting ignored,
engine FSM integration 98, CLI library 789 passed with 1 preexisting ignored,
mock HTTP 32, ACP 14, TUI suites 167 and 61, and all five tmux suites.

### `535d36e` — bounded finalization and recovery

Five focused tests covered raw checkpoint classification, permanent failure
with a reserved retry command, deterministic capped checkpoint recovery,
transient recovery, and interruption idempotence. Five mutations were caught:
removing the terminal-attempt cap, retiring after checkpoint failure, a SQL
marker filter that overwrote an already-terminal row, a synchronous command
receiver drain that lost a reserved retry reply, and removing the cap while
forcing bounded outcome construction to fail. A separate run with a reduced
outcome-size limit drove the bounded error through the real owner; its cap
mutation was caught. All temporary changes were restored.

The workspace run passed formatting, diff checks, all-target Clippy with
benchmarks, locked workspace tests, and all five tmux suites. Counts included
engine library 768 passed with 2 preexisting ignored, engine FSM integration
98, CLI library 789 passed with 1 preexisting ignored, mock HTTP 32, and ACP 14.
An earlier deep gate also passed its engine, CLI, TUI, ACP, all five tmux,
profiling, benchmark, framework, gate-coverage, and 1,024-case repaint checks.
Its recorded counts were engine library 765 passed with 2 preexisting ignored,
engine integration 98, CLI library 789 passed with 1 preexisting ignored,
mock HTTP 32, ACP 14, and repaint 5.
