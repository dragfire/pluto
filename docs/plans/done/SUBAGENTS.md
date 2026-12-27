# Subagents

## Status

Implementation phases 0a, 0b, 1, 2, and 3 are shipped; the contracts below describe current behavior. `subagent_result` takes explicit IDs or, with `ids` omitted, pages through the active operation's durable rows; the omitted-ID contract is in the [result-collection design](../SUBAGENT_RESULT_COLLECTION.md), which supersedes the explicit-ID-only `subagent_result` shape below.

At behavioral revision `ddc673e`, formatting, diff checks, workspace Clippy with benchmarks, and locked workspace tests passed. Revision-scoped implementation evidence is in the [design review's verification history](../../reviews/SUBAGENTS_DESIGN_REVIEW.md#implementation-verification-history).

## Review-correction design boundary

`pluto-engine` owns the provider-neutral child report contract, child-only
instructions, supervisor-owned finalization, and shared join/drain timing.
Provider wire details stay inside existing adapters; the agent catalog remains
the extension point. The root agent's spec and prompt do not change. Frontends
project existing engine events and do not introduce another report protocol or
user configuration surface.

The existing heading parser extracts Summary, Verification, and Unresolved
sections (accepting Remaining work for Unresolved); a partial or unstructured
response keeps the bounded fallback rather than gaining verification claims the
model did not provide. Child-only system instructions ask for those sections,
actual check results or `Not run` with a reason, and explicit unresolved work;
the root prompt remains unchanged. Unknown agents remain typed failures,
malformed stored rows fail per item, and a failed terminal commit retains its
finalizer and capacity slot for at most eight terminal/history attempts, using
50 ms exponential backoff capped at one second. It then attempts a durable
recovery checkpoint immediately and retries only that checkpoint at the one
second cap. Ownership remains until storage confirms safe retirement, which is
reported as a persistence failure with no fabricated terminal outcome/event or
successful cancel result.
No provider-specific wire type or new configuration key is introduced.

For status pagination, durable child records keep positive `u16` domain
ordinals, while SQL positions and high-water marks use raw signed `i64` values
so a malformed ordinal row can still occupy and advance a page slot. The store
returns `SubagentPageEntry::Record(Box<SubagentRecord>)` or a per-row `Failure`
with an optional validated canonical ID. Failures with a validated canonical
ID stay in the existing `failed` bucket; rows without one project into bounded
`failed_rows` entries containing only the raw ordinal and a bounded typed
failure. Explicit-ID requests cannot contain that bucket. Cursors remain
opaque and root-bound:
`sa2` carries signed positions, while legacy `sa1` cursors remain accepted.
Frontends keep usable sibling records when one row fails. This is internal
status/persistence evolution, not a user configuration or provider extension.

**Subagents are coordinated by the parent agent through tools.** There is no
user command surface for managing them. The user sees them, inspects them,
answers their approval requests, and interrupts them — none of which requires
typing a command.

This document holds the current design. Review history and the rationale for
settled choices live in `docs/reviews/SUBAGENTS_DESIGN_REVIEW.md`.

Unresolved product decisions outside this implementation remain collected at
the end.

## What this adds

A **subagent**: a second agent running under its own `AgentRunner`, spawned by
the parent model through a tool call. The parent delegates parallel work,
continues its own, messages a child, collects results, and cancels what is left.
Five tools cover that; the supervisor behind them stays authoritative.

## What already exists

Verified against source:

| Capability | Where | State |
|---|---|---|
| Explicit background-task ownership, graceful shutdown with bounded abort escalation, a registrar for effect-spawned tasks | `pluto-cli/src/runtime/session.rs` (`RuntimeSession`, `ShutdownReport`, `SHUTDOWN_JOIN_TIMEOUT`, `MUTATION_DRAIN_TIMEOUT`, `TaskRegistrar`) | Done. The P2 prerequisite named in `ARCHITECTURE_CODE_QUALITY_REVIEW.md`. |
| Agent definition: system prompt, tool filter, budget, optional model pin | `agent/spec.rs`, `agent/catalog.rs`, `~/.pluto/agents/*.md` | Done. A subagent needs **no new definition format**. |
| Per-operation resource limits | `agent/budget.rs` (`PromptTurnBudget`) | Done. |
| Graceful cancellation with durable finalization in one transaction | `agent/runner.rs`, `history.rs` (`finalize_interruption`) | Done. |
| Mid-operation messaging with ids, acks, bounds, typed rejections | `agent/protocol.rs` (`SteerRequest`, `SteerId`, `SteerRejection`) | Done. |
| Concurrent tool dispatch, one task per call in a batch | `agent/runner.rs` (`spawn_tool_task`, `ExecutingTools { pending }`) | Done. Several `subagent_*` calls in one batch run concurrently. |
| Tool results persisted as `Role::Tool` before the result event | `agent/runner.rs:2818` | Done. This is why a *pulled* report needs no bespoke insertion path. |
| Draining for un-abortable blocking writes | `tools/context.rs` (`MutationSupervisor`) | Done. |
| Per-path mutual exclusion across a read-modify-write, process-wide, revision evidence checked and refreshed inside the guard, sorted + deduplicated batch acquisition, writer attribution, bounded cancellable acquisition | `tools/fs/mod.rs` (`MutationLocks`), `tools/fs/edit/mod.rs`, `tools/fs/write.rs`, `tools/session_changes.rs`, `identity.rs` | Phase 0a. Existing-file overwrites require a session read or current explicit digest; the read step adds request/context cost to blind overwrite workflows. Lock waits default to five seconds and identify the current holder. See "Concurrent writes". |
| Expandable tool rows, status band, keyboard expansion | `ui/toolview.rs`, `ui/components/state_band.rs` | Done. Carries the whole user-facing surface here. |

The supervisor, persistence, UI, and frontend adapters described below are
implemented. Phasing records what shipped; revision-scoped evidence is in the
[design review history](../../reviews/SUBAGENTS_DESIGN_REVIEW.md#implementation-verification-history).

## Naming

`task` is already taken: `update_plan`'s items are "tasks" throughout the UI
(`ui/task_list.rs`, `TaskListView`, `MAX_TASK_ROWS`, `MAX_TASK_BODY_LINES`), and
the status band renders them. Naming a subagent a "task" puts two unrelated
meanings in the same band, rows apart.

Vocabulary: domain noun **subagent**, id `SubagentId`, supervisor
`SubagentSupervisor`, tools `delegate` and `subagent_*`.

## The agent-facing tool surface

Five tools. Separate tools rather than one with an action enum, because the
argument shapes genuinely differ and a tagged union would push required-field
validation into hand-written checks. They are registered only where delegation
is available, so an agent that cannot delegate pays no schema budget.
Tool descriptions and parameter schemas for delegation-enabled tools are
serialized with every primary model request. They consume context and can shift
compaction thresholds; added detail trades those prompt tokens against
reducing mistaken tool calls.

```rust
/// Spawn a child. See "Ownership" for what `mode` decides.
delegate {
    agent: String,          // enum schema built from AgentCatalog
    prompt: String,
    mode: DelegateMode,     // await (default) | spawn | detached
    title: Option<String>,  // short label for the user's view; derived if absent
} -> { id: SubagentId, ordinal: u16, outcome: Option<SubagentOutcome> }

/// Inspect children of this session, running and finished.
subagent_status {
    ids: Option<Vec<SubagentId>>,   // explicit ids or omitted for a page
    cursor: Option<String>,        // opaque continuation, page mode only
    limit: Option<u8>,             // page size, defaults to 32
} -> {
    subagents: Vec<SubagentSnapshot>,
    failed: Vec<(SubagentId, SubagentFailure)>,
    failed_rows: Vec<{ ordinal: i64, failure: SubagentFailure }>,
    next_cursor: Option<String>,
}

/// Steer a running child.
subagent_send {
    id: SubagentId,
    text: String,
} -> { route: MessageRoute }        // Steered for every accepted child message

/// Await or retrieve results, for one child or several.
subagent_result {
    ids: Option<Vec<SubagentId>>,   // 1..=MAX_RESULT_IDS, across live and retired; omit to page the operation
    cursor: Option<String>,         // page scope only; opaque, bound to root, operation, and runtime
    limit: Option<u8>,              // page scope only; 1..=MAX_RESULT_IDS, default MAX_RESULT_IDS
    mode: ResultMode,               // required; wire values: ready | any | all
    timeout_secs: Option<u32>,      // 0..=MAX_RESULT_TIMEOUT_SECS; validated but ignored for `ready`
} -> {
    finished: Vec<(SubagentId, SubagentOutcome)>,
    pending: Vec<SubagentId>,
    failed: Vec<(SubagentId, SubagentFailure)>,
    timed_out: bool,
    // page scope only:
    failed_rows: Vec<{ ordinal, failure }>,
    next_cursor: Option<String>,
}

/// Request cancellation with bounded escalation and mutation draining.
subagent_cancel {
    ids: Vec<SubagentId>,           // 1..=MAX_CANCEL_IDS
} -> {
    cancelled: Vec<(SubagentId, CancelOutcome)>,
    failed: Vec<(SubagentId, SubagentFailure)>,
}
```

`MAX_RESULT_IDS` is an independent request bound (`32`); validate the raw input
length before de-duplicating IDs. It is not the live actor limit. A query can
include finished rows, so four live children and three retired children are all
valid in one seven-id request. Each distinct requested id is accounted for
once, preserving first-occurrence order within each result bucket.

`subagent_cancel.ids` is bounded independently to `1..=MAX_CANCEL_IDS` (32),
checked on the raw input before de-duplication. It is not an actor-concurrency
bound; each distinct valid ID is attempted once.

```rust
pub const MAX_RESULT_IDS: usize = 32;
pub const MAX_CANCEL_IDS: usize = 32;
pub const MAX_SUBAGENT_ID_BYTES: usize = 64;

pub enum ResultMode { Ready, Any, All }

pub struct SubagentChoice {
    pub name: String,
    pub description: Option<String>,
}

pub struct SubagentSnapshot {
    pub id: SubagentId,
    pub ordinal: u16,
    pub agent: String,
    pub title: String,
    pub mode: DelegateMode,
    pub status: SubagentStatus,
}

pub enum StatusScope {
    Ids { ids: Vec<SubagentId> },
    Page { cursor: Option<String>, limit: Option<u8> }, // opaque root-bound sa2/sa1 token
}

pub struct StatusSet {
    pub ordered_ids: Vec<SubagentId>,
    pub subagents: Vec<SubagentSnapshot>,
    pub failed: Vec<(SubagentId, SubagentError)>,
    pub failed_rows: Vec<(i64, SubagentError)>, // page rows with no validated canonical id
    pub next_cursor: Option<String>,
}

pub struct ResultSet {
    pub finished: Vec<(SubagentId, SubagentOutcome)>,
    pub pending: Vec<SubagentId>,
    pub failed: Vec<(SubagentId, SubagentError)>,
    pub timed_out: bool,
}

pub struct SubagentFailure {
    pub code: String, // stable host-error variant code
    pub message: String,
}

pub enum CancelOutcome { Cancelled, Killed, AlreadyFinished }

pub enum CleanupIncompleteReason {
    ProducerStopPending,
    MutationsStillRunning,
    FinalizationPending,
    EventRelayPending,
}
```

`SubagentId` is a bounded canonical opaque string of at most
`MAX_SUBAGENT_ID_BYTES` ASCII bytes. It is generated as `sa_` followed by 32
lowercase hexadecimal digits. Runtime parsing rejects ordinal-shaped,
noncanonical, or over-limit input before per-ID work; IDs are never truncated
or echoed in an unbounded error message.

The tool wire values for `ResultMode` are lowercase `ready`, `any`, and `all`.
`ready` returns finished outcomes immediately and represents pending children
as bare IDs, without activity states. Use `subagent_status` for `working`,
`waiting_approval`, `waiting_writer`, `cancelling`, or terminal states; status
never includes report bodies. Explicit status `ids` cannot be combined with
`cursor` or `limit`; that whole-call error is `InvalidStatusScope`.

Each tuple in `subagent_cancel.cancelled` retains its `SubagentId`. `Cancelled`
and `Killed` mean the child transcript and terminal outcome row are durable;
`AlreadyFinished` means a durable terminal row already exists. A failed durable
finalization is a per-id `SubagentError::Persistence`, returned in `failed`, and
is never mapped to a successful `CancelOutcome`.

The host port keeps typed `SubagentError`s in `StatusSet`, `ResultSet`, and
cancel entries. `SubagentFailure` is the public bounded `{ code, message }`
projection for tool output; it is not the typed error returned by the host.
Tool JSON projects an error to its stable code and bounded `Display` message;
it does not serialize source `HistoryError`/`RuntimeError` values. Page errors
without a validated ID are returned as `{ ordinal, failure }` in
`failed_rows`, never with the stored raw ID. A per-id failure remains ordinary
output data: `Tool::execute` returns `Ok(ToolOutput)` containing the mixed JSON,
so successes are persisted through the normal `Role::Tool` result path. Only a
whole-call failure becomes `ToolError`/`ToolFailed`.

`subagent_result.ids`, when supplied, must contain between one and
`MAX_RESULT_IDS` ids, independent of `max_concurrent`, and cannot be combined
with `cursor` or `limit` (`InvalidResultScope`). Omitting `ids` selects one page
of the current operation, which is the mode in which `cursor` and `limit` are
accepted; see the [result-collection design](../SUBAGENT_RESULT_COLLECTION.md).

`subagent_status` accepts at most `MAX_RESULT_IDS` explicit IDs. Omitting
`ids` requests a bounded page rather than every session row; its default page
size and maximum are both 32. Explicit `ids` cannot be combined with `cursor`
or `limit` and return `InvalidStatusScope`.

`SubagentId` is the stable identity the model uses. **Ordinals are UI labels
only** — monotonic per root session, never reused, shown to the user, and never
required as a tool argument. A model that has only an ordinal has nothing the
supervisor will accept.

`delegate` returns `outcome: Some(..)` for `mode: await` and `None` otherwise,
so one tool covers both without the model parsing a different shape per mode.

### Contracts

Which tools accept which children:

| Tool | Running | Cancelling | Finished | Unknown |
|---|---|---|---|---|
| `subagent_status` | snapshot | pending cleanup snapshot | terminal-status snapshot, including after resume | per-id `failed: UnknownSubagent` |
| `subagent_send` | yes | **no** — `SubagentStopping` | **no** — `SubagentFinished` | `UnknownSubagent` |
| `subagent_result` | waits per `mode` | remains in `pending` | outcome in `finished` | per-id `failed: UnknownSubagent` |
| `subagent_cancel` | joins shared finalizer | joins same finalizer or reports incomplete | benign: `AlreadyFinished` | per-id `failed: UnknownSubagent` |

`send` to a finished child is a **typed error, never a silent restart.** A
subagent is one run (below); reviving it would quietly give one row two
outcomes. `cancel` on a finished child is *not* an error, because the caller's
intent is already satisfied and a lost race should not read as a failure. The
asymmetry is deliberate: `send` would change state, `cancel` would not.

`send` to a child whose terminal cleanup has started returns
`SubagentStopping`; it cannot enqueue fresh work while the retained finalizer
waits for existing mutations to settle.

Typed errors, all `SubagentError` variants:

```rust
UnknownSubagent(SubagentId),           // also covers another session's child
InvalidSubagentId,                      // noncanonical or over MAX_SUBAGENT_ID_BYTES
SubagentFinished(SubagentId),          // send to a retired child
SubagentInProgress(SubagentId),         // registered without a live owner
UnknownAgent { name, available },
ConcurrencyLimit { live, max },
InvalidResultIdCount { requested, max }, // empty or over MAX_RESULT_IDS
InvalidResultScope,                      // explicit ids combined with page arguments
InvalidResultPageLimit { requested, max },
InvalidResultCursor,                     // malformed or scoped to another root, operation, or runtime
InvalidCancelIdCount { requested, max }, // empty or over MAX_CANCEL_IDS
InvalidStatusScope,                      // explicit ids combined with page arguments
InvalidStatusIdCount { requested, max },  // empty or over MAX_RESULT_IDS
InvalidStatusPageLimit { requested, max },
InvalidStatusCursor,                     // malformed or scoped to another root
StatusEntryTooLarge,                     // per-id status projection exceeds its bound
InvalidTimeout { max },
OperationClosed { operation },         // spawn after cleanup began
SubagentStopping(SubagentId),          // terminal cleanup has begun
MessageRejected { id, reason },
MessagePersistenceFailed(SubagentId),
CleanupIncomplete { reason: CleanupIncompleteReason },
DetachedUnavailable,                   // frontend cannot deliver later-turn notices
Spawn(#[source] Arc<RuntimeError>),
Persistence(#[source] Arc<HistoryError>),
HostGone,
MissingOccurrence,
MissingOperation,
EmptyPrompt,
EmptyMessage,
InvalidHostResponse,
```

A child belonging to another session reports `UnknownSubagent` rather than a
distinct "not yours", so the model cannot enumerate other sessions by probing.

**Per-child batch failures.** Explicit-id `subagent_status` queries and all
`subagent_result` and `subagent_cancel` requests account for each distinct id
independently. A lookup, finalization, or host error for one id goes in that
id's `failed` entry; it never discards successful sibling entries. In a status
query with omitted `ids`, failure to enumerate the session's children before
any ids are known is a whole-call error. Another session's id remains
`UnknownSubagent` and is indistinguishable from a nonexistent id.

An omitted `ids` list requests one bounded status page, not every child. The
page defaults to 32 entries and accepts limits `1..=32`. Explicit IDs are also
bounded to `1..=MAX_RESULT_IDS` raw inputs before de-duplication. The wire
adapter rejects combining IDs with cursor/limit arguments, then constructs the
closed `StatusScope::Ids` or `StatusScope::Page` domain value. Page cursors are
opaque and scoped to the root session; malformed, expired, or foreign-root
cursors fail validation before listing. `sa2` cursors carry signed raw `i64`
positions and high-water marks; the reader also accepts legacy `sa1` cursors.
A page uses that raw ordinal keyset and a captured high-water mark, so it issues
a SQL `LIMIT` query instead of loading all rows and truncating. Each selected
row consumes one page slot even if its snapshot or ID validation fails, and
`next_cursor` advances over failed rows too. New children above the captured
high-water mark belong to a later listing. Explicit-ID queries return
`next_cursor: None` and cannot return `failed_rows` because they address only
validated canonical IDs.

For `subagent_result`, ids with lookup errors are settled into `failed` and are
never registered as waiter dependencies. `ready` returns finished outcomes
immediately and bare pending IDs; it does not include activity states.
`any` returns immediately if `finished` is already nonempty; otherwise it waits
for the first returned outcome among the remaining valid waitable children. A
per-child failure does not fail fast and waiting continues for valid siblings.
`all` waits until every remaining valid waitable child has
finished or failed. If no valid child remains to wait for, including when all
ids failed lookup, return immediately with `timed_out: false`. The three
result buckets are disjoint; no unknown id appears in `pending`.

`timeout_secs`, when supplied, must be in `0..=MAX_RESULT_TIMEOUT_SECS` for
every mode. `ready` validates an in-range value and ignores it; `any` and `all`
forward the bounded value, including zero and the maximum. An over-limit value
returns `InvalidTimeout` before result collection. If an `any` or `all` timeout
expires while valid children remain pending, return `timed_out: true`,
preserving already `finished` and `failed` entries and listing only
still-waitable children in `pending`. The timeout cancels only the waiter, never
the child. These mixed results remain a successful tool result; the caller can
inspect failures without losing sibling outcomes.

A child whose finalizer is still waiting for tracked mutations remains
`Cancelling`; `subagent_status` exposes that pending cleanup, and
`subagent_result` places it in `pending` until its durable terminal row commits.
The cancellation caller can receive `CleanupIncomplete`, but the child has not
been finalized and is not reported as `Cancelled`, `Killed`, or `AlreadyFinished`.

For status and result collections, every distinct input id appears in exactly
one bucket in first-occurrence order within that bucket. For cancellation,
attempt each distinct requested child once and return its ID in exactly one of
`cancelled` or `failed`, preserving first-occurrence order. A typed per-id
failure must not stop processing siblings. Do not use fail-fast `?` or
`try_join_all` in a way that discards established results or aborts sibling
work. The outer host `Result` is reserved for invalid whole-call arguments, an
unavailable host detected before per-id processing starts, or failure to
enumerate the session for `subagent_status` when `ids` is omitted and no result
IDs exist yet. If the host fails after processing begins, return `HostGone` for
affected ids and preserve results already established; never use outer `Err` to
discard them.

**A timeout stops the waiter, never the child.** The child keeps running and
stays collectable by a later call. Nothing about asking for a result with a
deadline implies cancelling the work.

**Concurrent calls.** Several `subagent_*` calls in one batch run concurrently,
as every tool batch does. Two `subagent_result` calls naming the same child
independently return its bounded outcome if terminal, or keep it in `pending`
while it is still running or cancelling. A per-ID storage error goes into that
call's `failed` bucket without suppressing other IDs. A `subagent_cancel` and a
`subagent_result` naming the same child in **one batch** have no ordering
guarantee: result collection may see a pending child or its committed outcome,
and cancel may return a per-ID outcome or cleanup error. The tool descriptions
state these result buckets without promising an order the runner does not
provide.

**Parent cancellation during a wait.** The waiting tool task is aborted, as any
tool task is. The children themselves are handled by ownership, below — not by
the aborted waiter, which cannot run cleanup from a dropped future.

**Retrievability.** A finished child's terminal status and bounded outcome are
stored in the `subagents` table, so `subagent_status` returns its terminal
status snapshot and `subagent_result` its outcome after retirement and process
restart. Retrieval is a pure read and therefore idempotent; calling it twice
returns the same data twice and marks nothing.

## A subagent is one run

```rust
pub enum SubagentStatus {
    Working,
    WaitingApproval,                      // blocked on a human decision
    WaitingWriter { holder: WriterId },    // blocked acquiring a path
    Cancelling,
    Finished(TerminalStatus),
}

pub enum TerminalStatus { Completed, Cancelled, Killed, Failed, BudgetExhausted }
```

Only after the supervisor-owned finalizer commits a terminal outcome is the
actor **retired**: its loop is joined, tracked mutations are settled, and its
runner and contexts can be dropped. Until then, including after a bounded drain
returns `StillRunning`, the child remains `Cancelling` and occupies its live
slot. The child's session transcript and `subagents` row persist, which is what
makes results retrievable after a resume.

Ordinals are allocated as `max(ordinal) + 1` over the root's stored rows, so the
counter survives a restart. Deriving them from a live-children count would
restart at `#1` after a resume and make a label mean two different things.

### Structured outcomes

```rust
pub struct SubagentOutcome {
    pub status: TerminalStatus,     // Completed | Cancelled | Killed | Failed | BudgetExhausted
    pub summary: String,            // bounded; see "Bounds"
    pub changed_files: ChangedFiles,
    pub verification: Vec<String>,  // what was run, and its result
    pub unresolved: Vec<String>,    // what the child could not finish
    pub truncation: OutcomeTruncation,
}

pub struct OutcomeTruncation {
    pub summary: bool,
    pub verification: bool,
    pub unresolved: bool,
}
```

`verification` records what was run and is explicitly **not** treated as proof —
it is what a reader needs to judge the claim. **Partial results survive
cancellation**: a cancelled child still returns an outcome carrying whatever
`summary`, `changed_files`, and `unresolved` it reached.

### `changed_files` must not promise what the ledger cannot give

Phase 0a adds a `BTreeSet<WriterId>` to each tracked path, so the shared ledger
can distinguish root-only, child-only, and shared tracked writes. It still
cannot observe `bash` writes or make the capped ledger complete:

- `record_change` is called only from `write_file` and `edit_file`, so
  **`bash` writes never register at all.**
- The session floor is captured on the *first* change to a path and never
  refreshed; later mutations only advance `post_digest`. A chain of edits
  therefore **collapses to one entry**, deliberately, for the cumulative
  `/diff` property.
- Past `MAX_TRACKED_PATHS` new paths are dropped with a `tracing::warn!`, so the
  set can be **incomplete even for tracked writes**.

The Phase 1 outcome must state those limits rather than overclaiming:

```rust
/// The Phase 0a ledger stores a writer set because it collapses a chain of
/// mutations into one entry, so a path edited by root and child has both.
pub struct ChangedFiles {
    /// Paths this child wrote through write_file/edit_file.
    pub tracked: Vec<String>,
    /// Those of `tracked` another writer also touched. Not this child's alone.
    pub shared: Vec<String>,
    /// This child could run bash, so writes outside the ledger were possible
    /// and are not listed here.
    pub untracked_writes_possible: bool,
    /// The ledger hit MAX_TRACKED_PATHS or the bounded outcome omitted paths.
    pub truncated: bool,
}
```

`record_change` takes the `WriterId` from the calling context, which is the same
identity "Attribution and bounded waiting" needs for the mutation lock — one
notion of "who is writing", not two.

`untracked_writes_possible` is derived from the child's `WriteCapability`, so it
is set whenever the child held `bash`, whether or not it used it. Claiming
otherwise would require observing shell writes, which nothing here does.

## Ownership: nonblocking is not detached

`mode` represents both whether delegation blocks and whether the child belongs
to the operation, keeping unsupported combinations unrepresentable:

```rust
pub enum DelegateMode {
    /// Blocking. Operation-owned by construction.
    Await,
    /// Returns an id immediately. Operation-owned.
    Spawn,
    /// Returns an id immediately. Survives the operation.
    Detached,
}
```

`Await` and `Spawn` children are **operation-owned**, keyed by `OperationId`.
`Detached` children are not. Blocking-and-detached is unrepresentable, which is
the point of one enum over two booleans.

What happens to an operation-owned child when the operation ends:

| Operation ends by | Operation-owned children | Detached children |
|---|---|---|
| normal completion | cancellation requested; settled children finalize, bounded incomplete cleanup remains retained and visible | keep running |
| cancellation (Esc) | same finalizer path; pending cleanup remains retained | keep running |
| budget exhaustion | same finalizer path; pending cleanup remains retained | keep running |
| infrastructure fault | same finalizer path; pending cleanup remains retained | keep running |
| session shutdown | finalization requested; bounded incomplete children remain retained while runtime lives | same bounded finalization |

The four operation endings go through `finalize_operation`, including **normal
completion**. Session shutdown is separate session teardown: it runs
`shutdown_all` and then `drain_retained`, covering both operation-owned and
detached children. A child still doing physical work after the bounded deadline
is not an orphan: its operation remains closed and retained by the supervisor
with the same finalizer and contexts. Leaving work running without that closed
ownership would be the leak.

**Decided: explicit collection is required.** The parent must call
`subagent_result` before finishing; cancelling leftover children at normal
completion is the safety net, not the mechanism. Automatically holding the
operation open until children finish was considered and rejected: it would let
them *complete* after the parent had already given its final reply, so their
later results could not be incorporated into that reply. Making the parent
collect first is a larger workflow change than it appears, and this design does
not make it silently.

The notice on normal completion therefore matters: a model that forgets to
collect loses the chance for the parent's final reply to incorporate those later
results, and the user must be told what cleanup was requested rather than left
wondering why a child vanished. Successful normal cleanup emits a nonterminal
`AgentEvent::Progress` with the count of operation-owned leftovers it stopped
and settled. If bounded cleanup remains pending, a separate progress event
includes the affected child IDs while tracked writes may still be in flight;
`delegate`'s description states the collection obligation. This cleanup notice
is distinct from a Detached completion notice, which can make a finished result
available to a later parent turn.

**Detached children survive parent cancellation** because detaching was an
explicit request. The transcript preserves the ordinary `Interrupted by user`
receipt and adds a separate notice when detached children remain, such as
`1 detached subagent is still running`. Session shutdown stops them.

`Detached` is available in the interactive TUI, where a selected live row is
visible before Esc targets that child. With no child selected, Esc retains its
root-operation meaning. ACP and headless keep `Detached` unavailable because
their current interfaces do not offer the same selected-row cancellation and
later-turn notice interaction. Second-Esc escalation remains rejected: Esc
stops the selected child or current root operation, not an unnamed sibling.

## Result delivery: one policy, two artifacts

A `subagent_result` tool plus asynchronous report injection would deliver the
same payload twice. The resolution is not a guard but a split, so duplication is
structurally impossible:

- **The report body reaches the parent only as a tool result.** Both
  `delegate { mode: await }` and `subagent_result` return an outcome; neither
  asynchronously injects a report body. Each outcome reaches durable history
  through the ordinary tool-result path, which already persists as `Role::Tool`
  (`runner.rs:2818`). No bespoke insertion or exactly-once transaction is
  needed: a pure read cannot double-deliver.

  Repeated explicit retrieval therefore produces repeated tool results, and
  that is correct rather than a duplicate: the parent asked twice.
- **A bounded completion notice is pushed**, and only for **detached** children,
  whose results would otherwise never reach a parent that has moved on. One line
  per finished child, capped at `MAX_NOTICE_BYTES`, naming the `SubagentId` and
  its status — never the summary. It says *a result exists*; reading it is a
  tool call.

Operation-owned children need no automatic result-completion notice while the
operation is running: the model can collect with `subagent_result`.
`finalize_operation` covers forgotten results with the separate user-facing
cleanup notice described under Ownership.

Detached finalization persists a stable pending notice, not a root transcript
message. At the next root request boundary, the runtime inserts the bounded
notice and marks it delivered in one transaction. A parent that is `Idle` gets
the notice prepended to the next accepted user prompt; nothing resumes the
parent on its own. Paging and delivery are bounded, and overflow or a corrupt
entry is reported while usable notices continue to be considered.

### Bounds

`max_concurrent` bounds concurrency, not accumulation: a long session can retire
many sequential detached children.

```rust
pub const MAX_OUTCOME_BYTES: usize = 16 * 1024;
pub const MAX_STATUS_PAGE_SIZE: usize = 32;
pub const MAX_STATUS_ENTRY_BYTES: usize = 1024;
pub const MAX_STATUS_CURSOR_BYTES: usize = 256;
pub const MAX_STATUS_ENVELOPE_BYTES: usize = 512;
pub const MAX_STATUS_RESPONSE_BYTES: usize = 40 * 1024;
pub const MAX_FAILURE_MESSAGE_BYTES: usize = 512;
```

- **Every stored `SubagentOutcome` is at most `MAX_OUTCOME_BYTES`**, measured
  from its final compact JSON bytes including JSON escaping and truncation
  fields. Bound array counts and free-text fields before constructing the
  projection; truncate free text at UTF-8 boundaries with visible markers and
  omit overflow entries deterministically. Measure the final encoded outcome
  and trim additional whole entries until it fits, keeping all markers inside
  the limit. Never truncate canonical paths: omit whole path entries and set
  `ChangedFiles::truncated` for either ledger overflow or outcome projection.
  Maintain `shared` as a subset of `tracked`; omitting a tracked path also
  removes it from `shared`.
  `OutcomeTruncation` marks omitted/truncated summary, verification, and
  unresolved text, so no shortened outcome claims completeness.
- **Use one bounded outcome projection everywhere.** Awaited `delegate`,
  `subagent_result`, and `SubagentEvent::Terminal` carry the same stored
  projection. The complete final response and tool details remain in the child
  transcript. `subagent_status` contains no outcome/report body; the UI loads
  an outcome separately when expanding a finished row.
- **A status page is at most 40 KiB of serialized JSON.** Each of at most 32
  successful snapshots or failures is at most 1 KiB including escaped strings
  and its bounded ID; the cursor and remaining envelope fit within 512 bytes.
  Cursor bytes are capped at 256 as ASCII base64url, so JSON escaping remains
  bounded. If a stored status snapshot would exceed its
  entry cap, return a per-ID `StatusEntryTooLarge` failure and keep its page
  slot/cursor progress; bound that error's code/message projection within the
  same entry cap. Preserve canonical IDs instead of shortening them.
- **Bound every per-ID failure message** to `MAX_FAILURE_MESSAGE_BYTES` after
  JSON string escaping, with a visible marker if its display text is shortened.
  Error codes are closed variant names. Since `MAX_RESULT_IDS` and
  `MAX_CANCEL_IDS` are 32, and IDs, outcomes, and failure metadata each have
  finite encoded bounds, result and cancellation responses have a finite
  serialized size as well.

- **The store is authoritative; the in-memory queue is a cache.** Once a child's
  finalizer commits its outcome row, delivery drains pending notices; losing
  the queue to a restart costs nothing.
- **A full queue defers; it never drops a notice and never blocks a child's
  finalization.** Making finalization wait on queue capacity would let a UI
  backlog stall a child's durable write.
- **At most `MAX_NOTICES_PER_BOUNDARY`** are inserted at one boundary; the rest
  stay pending. Deferring is visible in the status band; dropping is not an
  option.
- **Each child's text ring is capped at `MAX_RING_BYTES`**, oldest-first, with
  the drop visible where the ring is shown.

## Boundary and extension point

`pluto-engine/src/agent/subagent/` is a new module, a **sibling** of
`AgentRunner`. The five tools reach it through one narrow, provider-neutral port
owned by the tool layer:

```rust
// tools/subagent.rs
#[async_trait]
pub trait SubagentHost: Send + Sync + fmt::Debug {
    async fn spawn(&self, req: SpawnRequest) -> Result<SpawnAccepted, SubagentError>;
    async fn status(&self, scope: StatusScope) -> Result<StatusSet, SubagentError>;
    async fn send(&self, id: &SubagentId, text: String) -> Result<MessageRoute, SubagentError>;
    async fn collect(&self, req: ResultRequest) -> Result<ResultSet, SubagentError>;
    async fn cancel(
        &self,
        ids: &[SubagentId],
    ) -> Result<Vec<(SubagentId, Result<CancelOutcome, SubagentError>)>, SubagentError>;
    fn roster(&self) -> Vec<SubagentChoice>;   // feeds delegate's enum schema
}
```

The tools hold an `Arc<dyn SubagentHost>`; the supervisor implements it. The
tools never name the supervisor's concrete type and the supervisor never imports
`Tool`. The supervisor *decides*, the tools *invoke*, the CLI *renders* — and
the supervisor must not import the words the CLI uses to describe a subagent.

A child is a **full `AgentRunner`**, not a lighter loop. Budgets, history
trimming, the read ledger, approval, grants, tool filters, and cancellation
finalization all already live there; a second loop guarantees drift. The runtime
uses an actor and event forwarder while the child runs, then retains one
supervisor-owned finalizer when terminal cleanup is claimed.

The one extension point is the existing `AgentCatalog`: `delegate`'s `agent`
parameter uses the catalog to build the schema shown to the model.
`AgentDefinition::description` becomes optional display text in each
`SubagentChoice`; a missing description remains absent. At runtime the
supervisor resolves the requested name and returns `UnknownAgent` before
spawning if it is unavailable. No new frontmatter key.

## The FSM

`Await` sits in `ExecutingTools { pending }` until the child finishes, then
reports `ToolCompleted`. `Spawn`, `status`, `send`, `cancel`, and a `ready`
`subagent_result` are ordinary short tool calls. A waiting `subagent_result` is
a long tool call, like `Await`.

No new persisted parent state or `AgentPhase` transition is added for subagent
waiting. Child request usage is charged from the provider source into the
shared token ceiling, and cumulative scoped usage is reported on the child's
terminal event. `SubagentActivityChanged` is a wake signal that makes the root
re-read its authoritative activity clock; it carries no usage. Child waits
remain ordinary tool work; no `agent_states` migration is needed.

Cleanup behavior *does* change. `halt_background_work` (`agent/runner.rs:2982`)
aborts every tool task, which drops a waiter while the supervisor-owned child
keeps running. A dropped future cannot perform async cleanup, so this can never
ride on a tool's `Drop`.

### Operation ownership lives in the supervisor

Ownership is authoritative in the **supervisor**, keyed by an `OperationId` the
parent mints when it accepts a prompt and passes down in `SpawnRequest`. The
parent never tracks child ids and so cannot hold a stale view of them.

Accumulating the owned set in the parent from a notification would race:
`drain_prompt_turn_inputs` (`agent/runner.rs:2940`) drops every input absent
from its allowlist during cleanup, so such a notification is discarded exactly
when cleanup needs it.

### Cleanup

```rust
#[async_trait]
pub trait SubagentCleanup: Send + Sync + fmt::Debug {
    /// Atomically close spawn admission for `operation` and request terminal
    /// finalization for each owned child. Waits only to the shared fixed bound;
    /// returns per-child failures/incomplete states, and retains any still-
    /// running producer/finalizer in the supervisor.
    async fn close_and_cancel(&self, operation: OperationId) -> CleanupReport;
}
```

Called from **one** place, a `finalize_operation` helper, on every path that
ends an operation. Scattering the call is how one path leaks a child.

**Admission close is the atomic part.** Under one lock the supervisor marks the
operation closed and returns its current child set. A spawn arriving afterwards
gets `OperationClosed`; a spawn already mid-registration holds that lock and
therefore appears in the returned set. There is no window in which a child
exists and is owned by nobody.

```rust
pub struct CleanupReport { pub children: Vec<ChildCleanup> }

pub struct ChildCleanup {
    pub id: SubagentId,
    pub outcome: ChildCleanupOutcome,
}

pub enum ChildCleanupOutcome {
    Finalized,
    FinalizationFailed(HistoryError),
    Aborted,            // bounded join escalated; finalizer completed afterward
    Panicked(String),
    Incomplete(CleanupIncompleteReason),
}
```

The parent does **not** block its own finalization on a child's store failure —
that would wedge the session on a transient database error. A bounded abort is
reported as `Aborted`; after successful supervisor finalization it has durable
status `Killed`. A panic is reported as `Panicked` and, after successful
`AgentFault` reconciliation, has durable status `Failed`. Surface these
abnormal cleanup outcomes even when finalization succeeds. Set
`finalization_failed` only when a terminal history or outcome commit fails; a
still-running mutation is a nonterminal incomplete cleanup, and a successfully
committed `Killed` outcome must not be overwritten by that marker. Attempt to
persist the marker after a commit failure and log if the store is unavailable;
a still-`running` row is already reconcilable at boot. The parent may proceed,
but it cannot report a clean terminal child result when its outcome commit
failed.

`Incomplete(MutationsStillRunning)` is different from a persistence failure:
the bounded drain returned while tracked work still runs. It is nonterminal,
does not write a terminal outcome or `finalization_failed`, and appears as
`CleanupIncomplete { reason: MutationsStillRunning }` in the per-ID failed
bucket returned to a cancel caller. The status row remains available as
`Cancelling`; the result remains pending. The parent can finish its own
operation with a cleanup report and a user-facing notice that tracked writes
may still be in flight, while the supervisor retains the closed ownership and
all contexts. It must not release the child slot, detach/reassign the child, or
let a new prompt, tool, LLM request, or mutation enter.

### Ordering, and the order is the guarantee

1. `close_and_cancel(operation)` — admission shuts first, so a tool task still
   running cannot spawn a child that outlives the snapshot.
2. Halt and join the LLM task and the tool tasks (existing behavior).
3. Drain this runner's own mutations.
4. Commit the parent's finalization transaction and emit the terminal event.

Admission closing before step 2 is what stops the tool tasks aborted in step 2
from each spawning a child in the interval.

## Cancellation, escalation, and terminal finalization

Every terminal cause goes through one supervisor-owned finalization task per
child: normal completion, `subagent_cancel`, operation cleanup, budget or actor
failure, and session shutdown. The supervisor atomically claims the task under
the child's lifecycle lock. All callers subscribe to its shared completion;
the cell also records nonterminal `Incomplete` progress. Dropping or timing out
one caller only removes that waiter. After its fixed deadline, later callers
observe the same incomplete state immediately, without starting another task.
The finalizer task is retained by the supervisor itself, outside cancellable
request futures and shutdown groups that may return at a deadline. Concurrent
callers cannot start another join, drain, history writer, or terminal-row
writer for the same child.

The child one-run actor reports a terminal proposal and partial output; it does
not independently perform terminal history or outcome-row writes. It may save
ordinary transcript messages while running, including the provider task's
partial assistant output before that task returns. The supervisor finalizer
alone joins/escalates the actor and tools, waits for tracked mutations,
reconciles terminal history, snapshots final changed files, commits the
terminal `SubagentOutcome`, and claims one `Terminal` publication. It notifies
terminal shared completion after the durable commit, independent of renderer
and event-channel delivery; a closed event channel logs lost delivery without
undoing the commit or rerunning finalization. Root runner behavior is unchanged.

The first accepted terminal intent owns the finalization cell. A forced abort
may upgrade its still-uncommitted intent to `Killed`; after a durable terminal
commit the outcome is immutable. A cancel caller that joins an existing
finalizer maps its committed status to `Cancelled` or `Killed` for those two
outcomes, and to `AlreadyFinished` for `Completed`, `Failed`, or
`BudgetExhausted`; this also handles normal completion winning the claim before
the cancel starts. The terminal-row write is conditional/idempotent: an
ambiguous retry rereads an existing committed outcome rather than overwriting
it. The same retained owner performs persistence retries autonomously, starting
after 50 ms and doubling the delay up to a one-second cap. Neither another
attempt nor a caller resets that schedule or starts a second writer; a database
outage keeps the child slot and owner until a durable terminal result or
recovery checkpoint is known. Its one
publication claim prevents duplicate terminal events; shared completion is
notified after the durable commit independently of event-channel delivery. A
closed render/event channel is logged as lost delivery and does not undo or
rerun finalization.

The owner makes at most eight terminal/history attempts. After the eighth
failure it never reruns outcome construction or terminal history writes; it
tries the durable recovery checkpoint immediately, then retries that checkpoint
at the one-second cap. Checkpoint retries have no attempt or time cap; if the
store remains permanently unreachable, the owner and capacity slot remain
retained indefinitely. Eight failed terminal/history attempts never authorize
an unconfirmed release: retirement requires a durable `finalization_failed`
marker, an already-terminal row, or confirmed row absence. Checkpoint
confirmation uses raw status without decoding the stored outcome. An unknown
or invalid status, or a database failure, is not confirmation, so the owner and
slot remain retained until a later checkpoint succeeds. Once confirmed, the
owner retires with a typed persistence error, closes and drains its forwarding
path, withdraws pending approvals when possible, and resolves cancel/retry
observers with failure.
Retirement emits no terminal outcome/event and no successful `CancelOutcome`;
boot recovery uses the durable marker for a later reconciliation pass.

The engine exports `SUBAGENT_JOIN_TIMEOUT` (500 ms) and
`SUBAGENT_DRAIN_TIMEOUT` (5 seconds), shared by supervisor finalization and the
CLI, headless, and ACP child-shutdown paths. Root-task shutdown keeps its
separate `RuntimeSession` join/drain bounds. Child finalization uses a fixed
schedule from the first claim; retries and new waiters do not reset it.

For a normal completion, the producer has already joined before the completion
proposal reaches the supervisor, so tracked mutations get the full five-second
grace from the claim time. For cancellation, set the join deadline to claim
time plus `SUBAGENT_JOIN_TIMEOUT`; request stop and join provider/tool work
through that deadline, then abort and join a loop that did not stop in time.
The drain deadline stays anchored to that same claim time plus
`SUBAGENT_JOIN_TIMEOUT` plus `SUBAGENT_DRAIN_TIMEOUT`. After producer work is
joined, drain tracked mutations only through that absolute deadline, even if
joining used the full stop bound. A successful drain ends write activity before
changed-file attribution and history finalization.

The owner schedule and waiter bounds are separate. `cancel_one` uses the first
claim's join-plus-drain deadline for a cancellation, or the drain deadline when
it joins a normal finalizer; an expired wait returns a bounded cleanup error
without cancelling the owner. `close_operation` and `shutdown_all` bound their
child observations, while `drain_retained` separately bounds observation of
retained finalizers, relays, and mutation state and returns a
`SupervisorDrainReport`. An incomplete result can reflect producer stop,
mutations, event relay, or finalization state; each API reports the state it
actually observes. None starts a second owner or writer. The owner continues to
quiescence and durable commit while retained by the supervisor, and no clean
terminal result is exposed until producers have joined, tracked mutations have
settled, and the outcome commit is known durable.

`MutationSupervisor::settle_within` can report `StillRunning` and reopens its
tracker; it does not cancel an unabortable blocking closure. At terminal intent,
close child prompt, tool, LLM, and mutation admission permanently, independently
of that tracker reopening. If a tracked commit outlives the drain, retain the
runner, execution and mutation contexts, producer handles, finalizer, and
closed operation ownership until the commit settles. The child stays
`Cancelling`, occupies its concurrency slot, rejects `send` with
`SubagentStopping`, and stays in `pending` for result collection. No terminal
outcome or event is written yet, and a sibling continues independently. The
operation may finish with an explicit cleanup report and user notice that
tracked writes can still be in flight; the child is not detached or reassigned.
Once the commit settles, the same finalizer snapshots the resulting changes,
finishes terminal history and the outcome row, then retires and publishes once.
This quiescence guarantee covers tracked mutations only; `bash` and external
writers remain outside it.

These are ordered durable steps in separate history and subagent-row writes;
there is no cross-transaction atomicity. Terminal outcomes are:

- `Completed`: the child reports normal completion after the final response is
  durable; the supervisor commits the final outcome.
- `Cancelled`: the supervisor's owner reconciles with
  `History::finalize_interruption(InterruptionCause::UserCancellation)`.
- `Killed`: bounded join escalates to abort, tracked mutations settle, and the
  owner reconciles with `finalize_interruption(InterruptionCause::Killed)`.
- `BudgetExhausted`: the runner reports the budget terminal path and partial
  results; the owner reconciles with
  `InterruptionCause::BudgetExhausted(kind)`.
- `Failed`: actor fault, `LlmFailed`, or `ToolTaskFailed` infrastructure
  failure. A normal tool error returned as a tool result need not end the
  actor. Fatal reconciliation uses `AgentFault`; the supervisor uses that path
  if panic prevents the actor from reconciling. If the store write fails,
  preserve recoverable `ExecutingTools` rather than writing root `Faulted`,
  which accepts `Prompt` to restart a root turn. The one-run child exits;
  boot reconciliation handles stale execution.

If terminal-history or outcome-row persistence fails after mutations settle,
report the typed failure through `CleanupReport`/the per-ID result and do not
return a clean terminal result. Attempt `finalization_failed`; after eight
terminal/history attempts, retry only its durable checkpoint. Retain ownership
and capacity until the store confirms a failed marker, an already-terminal row,
or row absence. A confirmed failed retirement returns a persistence error and
publishes no terminal outcome. `Aborted` remains surfaced with durable `Killed` after
successful bounded-abort finalization; `Panicked` remains surfaced with durable
`Failed` after successful fault reconciliation. A durably finalized `Killed`
row is not marked failed and remains authoritative after restart. An incomplete
mutation drain is not a persistence failure and is not marked
`finalization_failed`.

## Messaging

`subagent_send` routes **inside the child actor**, the only thing that knows its
own phase without racing:

- While its operation is in flight: enqueued as a steer and applied at the next
  model-request boundary. Acked `MessageRoute::Steered`.
- Once terminal cleanup claims the child but before the terminal row commits:
  rejected as `SubagentStopping`.
- After the terminal row commits: rejected as `SubagentFinished`. The
  supervisor-supplied initial seed prompt is the child's only prompt; an
  external message never recovers a failed run or starts a second one.

The lifecycle lock orders a send against finalization: the actor routes accepted
steers while its operation is active, and the supervisor resolves messages
after admission closes. Generic `Prompt` input is also dropped in a busy state
(`protocol.rs`), so child messages use the actor's steer route while its single
operation is active.

### Children run in one-run mode, and that is enforced in the actor

Admission closes **inside the actor**. A child runner runs in *one-run mode*:
the supervisor supplies one internal seed prompt; external prompt admission is
closed. After the operation reaches any terminal boundary, including budget
exhaustion, cancellation, normal completion, or an infrastructure fault, the
loop stops accepting prompts and returns. It never uses the root runner's
`Idle`/`Faulted` restart path. Once finalization begins, queued or new messages
resolve as `SubagentStopping` until the terminal row commits, then as
`SubagentFinished`, through the existing single publication point. The
supervisor's lifecycle check is a fast path; the actor still guarantees it
cannot accept a second prompt.

### `preempts_budget` asks two questions and must be split

`preempts_budget` (`agent/runner.rs:2921`) is an allowlist consulted at two call
sites that want different things:

- `next_wake` asks **"does this outrank an expired deadline?"** A non-preempting
  input is converted to `Wake::Deadline` after it has already been `recv`'d.
- `drain_prompt_turn_inputs` asks **"does this survive cleanup?"**

For the message input the answers are opposite: **yes** to the first, or it is
silently swallowed at a deadline, and **no** to the second, or a message
rejected by cancellation executes afterwards. Keep `preempts_budget` and
`survives_cleanup` separate, and classify every `AgentInput` variant
exhaustively in both. `SubagentActivityChanged` preempts an expired deadline so
the clock can be reread, and does not survive cleanup for an ending operation.
An omitted decision must be a compile error, not a wildcard default that
silently drops a new input.

### Cancellation invalidates queued messages

For an ordinary multi-turn root runner, cancellation ends the current prompt
turn and the actor returns to `Idle` to accept a later user prompt. That root
behavior stays unchanged. A child runner is one-run: cancellation finalizes its
operation, closes prompt admission, and exits. **Cancel wins.** Messages already
drained or rejected by cancellation resolve as `PromptTurnCancelled` or
`PromptTurnTerminated` through the existing single resolver. Other messages
after admission closes resolve as `SubagentStopping` while terminal persistence
is pending, and as `SubagentFinished` after commit, through that same resolver.
No rejected message enters child history or dispatches a provider request, and
no message can start a second child operation.

### Exactly one resolver

`subagent_send` must return deterministically even if the child dies mid-send,
so the pending registry lives in the **supervisor**: an actor cannot answer for
its own forced termination, since an abort runs no actor code.

Exactly-once is a property of the registry, not of a table of scenarios —
scenarios overlap during escalation. The actor can enqueue a rejection, be
aborted before the forwarder drains it, and the supervisor then resolve the
still-pending id, after which the delayed rejection arrives. So every outcome
funnels through one atomic claim:

```rust
impl PendingMessages {
    /// Atomically remove the entry. Exactly one caller receives `Some`.
    fn take(&self, id: &MessageId) -> Option<PendingMessage>;
}
```

Only the caller that successfully removed the entry publishes. The forwarder
calls `resolve` rather than emitting the actor's acknowledgement directly, so
the actor's ack is an internal signal and the supervisor owns publication —
which is what makes a delayed forward harmless rather than a second answer.

## Token accounting

Enforcement is a **shared ceiling consulted and charged at the point of use**,
not a notification. A notification gates nothing: a fast child can complete
several requests while the parent is behind on its inbox, so any bound derived
from the parent's fold is scheduling-dependent and unbounded in principle.

```rust
pub(crate) struct SharedTokenCeiling {
    limit: NonZeroU64,
    spent: Arc<AtomicU64>,
}

impl SharedTokenCeiling {
    pub(crate) fn new(limit: NonZeroU64) -> Self;
    /// Charge a completed response; absent provider usage does not charge.
    pub(crate) fn charge(&self, usage: Option<&TokenUsage>) -> bool;
    pub(crate) fn is_exhausted(&self) -> bool;
}
```

The charging contract, every clause load-bearing:

- **The completing runner charges, synchronously, at request completion, before
  admitting another request.** Routing the charge through the forwarder or the
  parent's inbox reintroduces the race the ceiling exists to close.
- **Root and operation-owned children charge the same counter.** A ceiling the
  parent's own spend does not reach is not a ceiling on the operation.
- **The parent's reporting fold must not charge.** It exists to emit the
  terminal event and populate the UI; charging there too double-counts.

**Attribution.** Child usage is charged to the spawning operation's
`BudgetUsage` in `reported_input_tokens`, `reported_output_tokens`, and
`tool_calls`. Child `model_requests` (serialized as `round_trips`) are not added
to the root. `active_millis` is the operation-level union clock described
below: it can include active child intervals, but never adds or sums per-runner
wall-clock counters.

**Reaction.** Crossing the ceiling takes the normal budget-exhaustion path,
which runs `finalize_operation` and therefore cancels operation-owned children.
Exhaustion stays a non-failure.

**Overshoot bound.** Each `AgentRunner` loop awaits and reaps its one provider
request before it can admit the next. Before admission, runners observe
`SharedTokenCeiling::is_exhausted()`; after a completed response,
`SharedTokenCeiling::charge(Option<&TokenUsage>)` updates the shared counter and
reports whether the cap is exhausted. This shared counter does not itself
enforce one-request-at-a-time behavior for callers. A reservation cannot be
sized in advance. Requests admitted while the shared ceiling is still available
may finish after another runner exhausts it. The bound is the configured limit
plus reported usage from at most one already-admitted/in-flight request per
participating runner: the root plus up to `max_concurrent` operation-owned
children. This is a request-count bound, not a fixed number of excess tokens;
request sizes are not reserved in advance. Detached children are outside the
operation ceiling.

**When the provider omits usage**, nothing is charged for that request, the
existing `BudgetWarning::TokenUsageUnavailable` says so, and the ceiling is
best-effort against that provider. The overshoot bound holds only for requests
whose usage was reported.

### Operation active time has one authoritative clock

The current `PromptTurnBudgetTracker::set_active` follows the root phase in
`TurnState::next_wake`; a root in `ExecutingTools` therefore counts time while a
child waits for human approval. For supervised operations, replace that root
active-time accounting with one private, provider-neutral, engine-owned activity
clock and transition ledger per accepted `OperationId`. It supplies the
operation's `BudgetUsage.active_millis`; it is not added to a second root or
child timer. The clock lives only for the accepted operation. It is transient
state, so it adds no persisted `AgentPhase` or schema migration; process-crash
reconciliation continues to finalize the interrupted operation as already
designed.

The authority is a private engine mechanism, not a new public extension point.
It accumulates the **union of active intervals** once, using Tokio's monotonic
clock. Root work changes, child `Working` / `WaitingApproval` / `Finished`
changes, operation-ownership membership, and result-waiter dependency membership
update the ledger synchronously at their source. Serialize those aggregate
transitions under one lock and take each transition timestamp inside that lock;
concurrent siblings then contribute one shared interval rather than summed wall
time. A finishing child or departing waiter updates the same authority so it
cannot leave stale activity behind.

For an operation, depended-on children are the **union** of its
operation-owned children and children referenced by currently suspended
`subagent_result` waiters. A child can be referenced by several operations, so
waiter subscriptions are keyed by the waiting `OperationId`; a detached child's
state change updates every subscribed operation even though the child has no
spawn ownership in those operations. Registering a dependency atomically
installs its subscription and captures the child's current authoritative state
under the same lock, so a concurrent child transition cannot be missed.
Subscribe only after that atomic check finds no result ready and immediately
before the waiter suspends; ready paths never subscribe. Remove the waiter
dependency synchronously on wake, before outcome loading or persistence resumes.
Terminal children contribute no active work.

Count actual root work and active depended-on child work; activity is true when
either exists. A root in `AwaitingLlm`, an ordinary tool call, or a child in
non-approval work keeps the operation clock active. A root's own
`AwaitingApproval` can pause with no child dependencies, but only while that is
the actual human-blocked root work. For child dependencies, pause only when
human-blocked work exists and no root or child work is active. An empty
dependency set is not a vacuous approval pause: child construction and
registration are real root tool work before any child or waiter exists. Only
actual suspension in a `delegate { mode: await }` or `subagent_result` waiter
counts as waiting; child construction, waiter setup, outcome loading,
serialization, and persistence remain root tool work before or after that
suspension. A terminal operation has a stopped clock, not an approval wait.

### Input wakes invalidate clock snapshots

The input-channel wake is still required because the parent can be asleep in
`next_wake` under a deadline while a child changes state, and rendering events
cannot drive engine control flow. The wake carries only an `OperationId` and
that operation clock's monotonically increasing revision:

The source transition commits to the authority before enqueueing this input or
rendering an event. Input delivery can be delayed by a full queue, so the
committed transition remains authoritative throughout that delay. If the input
receiver has closed, report the failed wake and keep the committed transition;
the closed operation makes no further budget decisions and must not roll back
clock state.

```rust
// Internal invalidation — never a child-state replay or public extension.
AgentInput::SubagentActivityChanged {
    operation: OperationId,
    revision: u64,
},
```

Receiving the wake only invalidates a cached snapshot: the runner rereads the
authoritative clock. Duplicate, delayed, out-of-order, and old-operation wakes
cannot replay state, rebank queue latency, regress a revision, or create
negative/double intervals.

`next_wake` rereads authority when arming or rearming a deadline. Expired-deadline
handling also rereads authority before deciding exhaustion: a deadline computed
before an approval pause is stale, but the operation still exhausts whenever
authoritative active elapsed time is at least the limit. Thus a delayed resume
counts real work from its source timestamp even before its wake is delivered,
and delayed deadline handling or an unrelated/stale wake cannot postpone real
exhaustion. The invalidation input must reach this reread even when an old
deadline has expired; it belongs in `preempts_budget`, not
`survives_cleanup` for an operation already ending.

### Inert by default

`PromptTurnBudget::max_total_tokens` is `Option` and defaults to `None`. With no
configured cap, the shared token ceiling does not exhaust. Existing per-runner
model-request, active-time, and no-progress limits still apply, as does the
model-silence watchdog. These per-runner limits do not provide a session-wide
token cap. Inventing a default token cap would silently alter existing
single-agent behavior. Detached children also remain outside the operation
ceiling, having no operation to charge.

## Concurrent writes

Children may write. Most of what that needs already exists: `MutationLocks`
(`tools/fs/mod.rs`) gives per-path mutual exclusion held across the entire
read-modify-write, with the read ledger consulted *and* refreshed inside the
guard. It is process-wide on purpose — `pluto-acp` hosts several sessions with
overlapping workspaces, so per-context tables would serialize nothing — which
means parent and child share it with no `ExecutionContext` plumbing. `edit_file`
sorts and dedups its batch paths before acquiring, for deadlock avoidance.

### Revision checks and process-local serialization

Before Phase 0a, `check_expected_digest_preflight` returned `Ok(())` when
`expected_sha256` was absent, so the default overwrite of an existing file had
no revision gate. Phase 0a adds the overwrite-specific rule: the current digest
must match either the supplied digest or the session's revision record, and a
missing or stale record refuses the write. A supplied matching digest can
authorize an unread target. The gate applies to root and child writers: a child
may finish after the root's last read, and an ungated root could then erase
that completed change. This adds a read/provider/tool-token cost to single-agent
workflows that previously overwrote blindly; after a refusal, reread and base
the replacement on current contents, or supply its current digest if already
known. New files and `WriteMode::Create` need no pre-existing revision. If an
external edit changes the file from the caller's
read or expected revision and remains visible at the preflight or staged digest
check, the write is refused. External writers do not use the path lock or
update the ledger, and a change after the last digest check but before rename
can still race the commit.

### Attribution and bounded waiting

Before Phase 0a the lock was an anonymous `Mutex<()>` taken with an unbounded
`lock()`. The Phase 0a lock now retains a `WriterId` holder while the blocking
mutation closure owns its RAII guard.

- Record the holder as `WriterId::Root | WriterId::Subagent(SubagentId)`.
- Try-acquire; on contention emit `AgentEvent::Progress` naming the holder,
  wait with cancellation for at most five seconds by default, then fail with a
  typed timeout naming the current holder. If a batch's deadline has already
  elapsed when a path is free, refuse that acquisition without a holder. The
  configured lock timeout must be positive. A multi-path edit has one deadline
  for its whole sorted acquisition. Progress delivery uses a nonblocking event
  send outside the lock-state mutex; a full or closed channel is logged and
  never extends the wait. Failing immediately would produce spurious errors on
  brief legitimate overlap, costing the model a recovery request.

### `bash` is write-capable, and is allowed

`bash` writes files neither the ledger nor the lock sees, and `mutation_lock` is
process-local, so an external editor or formatter is outside it either way. A
child holding *only* `bash` needs no filesystem tool to clobber a shared file.

```rust
pub enum WriteCapability {
    ReadOnly,    // none of edit_file, write_file, bash
    Tracked,     // fs tools, no bash: covered by the lock and ledger
    Untracked,   // bash present: writes Pluto cannot see
}
```

Resolve the child's effective `ToolFilter` at construction, classify it once
into this closed enum, and store and reuse the classification. Do not infer
capability from observed writes or repeat name-based checks at separate call
sites.

**Decided: `Untracked` is allowed.** Children get whatever their agent
definition grants, `bash` included, nothing withheld by default. `bash` is most
of what an agent does, and a child that cannot run a build or a test suite is
barely worth delegating to. The cost is paid in the guarantee's width rather
than the feature's usefulness. `WriteCapability` is therefore not a gate; it
stays because the contention message, the `WaitingWriter` status, and the
documentation need to name which kind of writer a child is, and because a later
decision to restrict it then has one place to change.

### The guarantee, at its real width

Load-bearing rather than contingent, because children run untracked writers by
default:

> Writes through `write_file` and `edit_file` are serialized against other
> cooperating filesystem-tool writes by a process-wide per-path lock. Replacing
> an existing file with `write_file` also requires matching revision evidence:
> read the file in this root or child session, or provide its current
> `expected_sha256`. Each child has a fresh read ledger, so the parent's read
> does not satisfy the child's overwrite gate. New-file creation is unaffected.
> `bash`, other processes, and editors do not use that lock and are not
> attributed in the change ledger. If their changed revision is still visible
> at a digest check and differs from the caller's read or expected revision,
> the tool refuses the write; detection is not guaranteed for a change that
> races after the last check and before rename.

Two consequences worth stating rather than discovering: `WaitingWriter` is not
the whole story, since an untracked writer neither waits nor is waited for, so
a user seeing no contention has not been told there is none; and
`changed_files` reports only attributed `write_file`/`edit_file` paths, marks
paths touched by another writer as shared, sets `untracked_writes_possible`
when `bash` was available, and marks truncation when either path cap was
reached. It is a bounded tracked-change report, not a complete inventory of
all writes. `write_file`'s revision requirement has a cost for small models that
overwrite files without first reading them; `edit_file`'s related authoring
tradeoffs are recorded in [EDIT_TOOL_SMALL_MODEL_FRICTION.md](EDIT_TOOL_SMALL_MODEL_FRICTION.md).

## Child execution context

A child's `ExecutionContext` is **derived, not cloned**. The type does not
derive `Clone`, and a derive here would be a silent correctness bug.

| Field | Child gets | Why |
|---|---|---|
| `workspace_root`, `policy` | shared | one confinement root, one sandbox decision |
| `changes` (`ChangeLedger`) | **shared** | `changed_files` and session diff must cover children |
| `mutations` (`MutationSupervisor`) | **fresh** | `drain` cancels a shared token and waits on every tracked write, so sharing it means one child's cancel cancels the parent's and its siblings' in-flight mutations |
| `read_ledger` | **fresh** | a child has read nothing. Sharing it lets the child's `edit_file` freshness gate pass on a file *the parent* read — the stale-write bug the ledger exists to prevent |
| `artifact_ledger` | **fresh** | keyed by the child's own tool-call ids |
| `plan` (`PlanLedger`) | **fresh** | the status band's task list belongs to the root; a child's plan shows in its own row |

The per-path mutation lock needs no entry: it is a process-wide static.

## Shutdown

Shutdown is **not** an operation boundary, and `finalize_operation` leaves
detached children alone. Draining a detached child's mutations does not stop its
provider requests, its shell processes, or writes it has yet to start — and
`MutationSupervisor::drain` *reopens* its tracker and installs a fresh token on
the way out (`tools/context.rs:396-405`), precisely so later mutations are still
tracked. Draining a running actor waits for the writes in flight and then lets
the actor queue more.

The order preserves the per-child finalization owner:

1. **Close admission globally.** No new child, in any mode, for any operation.
2. **Request finalization for every child**, operation-owned and detached alike.
   Each child's retained finalizer stops and joins producers, then drains that
   child's tracked mutations before history/outcome writes. It never finalizes
   an aborted child before this drain settles.
3. **Report retained work honestly.** `drain_retained` observes retained
   child finalizer and mutation state without starting a second child drain or
   writer. Frontends handle root cleanup through their existing shutdown
   paths. A `StillRunning` child result is reported; neither the child context
   nor finalizer is dropped while the runtime lives.

```rust
impl SubagentRuntimeHandle {
    pub async fn shutdown_all(&self, deadline: Duration) -> CleanupReport;
    /// Call only after `shutdown_all` has returned.
    pub async fn drain_retained(&self, deadline: Duration) -> SupervisorDrainReport;
}
```

### All frontend shutdown paths use it

The TUI's `RuntimeSession::shutdown`, headless `shutdown_actor`, and ACP
`SessionRuntime::shutdown` all call these engine-owned child APIs. They use the
shared `SUBAGENT_JOIN_TIMEOUT` and `SUBAGENT_DRAIN_TIMEOUT`; root-actor and
frontend-task joins retain their separate frontend bounds. Each path reports
child `Incomplete` and retained-mutation `StillRunning` results, and keeps the
supervisor, contexts, and owner task alive while its runtime lives. A bounded
response is not permission to finalize before a tracked mutation settles.

### Headless: the restriction narrows to `Detached`

The original restriction withheld *background* mode from headless because a
report was held for the user's next prompt and `pluto run` has no next prompt.
Agent-facing collection changes that: a `Spawn` child's result is retrieved by
the model with `subagent_result`, **within the same operation**, so nothing is
undeliverable. `Spawn` is therefore available in headless.

`Detached` is not. Its completion notices arrive in *later turns*, and headless
has one. So the withheld value narrows from "nonblocking" to "detached".

**Schema omission is advertisement, not enforcement.** `execute_call`
(`tools/mod.rs:402`) passes `&call.args` straight to `tool.execute`; nothing
validates arguments against the published schema, and a `#[serde(default)]`
field deserializes whatever arrives. A model that saw the value elsewhere, a
replayed transcript, or a crafted call all reach the same code.

Three detached-mode boundaries ship. The tool schema omits `detached` in
headless; `DelegateTool::execute_invocation` checks `DelegationCapability`
before calling even an accepting host; and `SubagentSupervisor::spawn_child`
checks its host capability for direct host callers. The adapter and direct-host
checks each have an actual runtime test, and the headless HTTP path exercises
the combined behavior. Depth-1 withholding of the subagent tools holds for a
different reason worth remembering — those tool *names* are excluded from the
child's `ToolFilter`, which `run_loop` enforces independently of any schema.

```rust
pub struct DelegationCapability {
    pub approvals: DelegationSupport,   // Full | DenyHostCalls | Unavailable
    pub detached: DetachedSupport,      // Supported | Unsupported
}
```

## Event model

```rust
pub enum AgentEvent {
    // ... existing ...
    Subagent { id: SubagentId, ordinal: u16, event: Box<SubagentEvent> },
}

pub enum SubagentEvent {
    Spawned {
        snapshot: SubagentSnapshot,
        occurrence: ToolCallOccurrence,
        model: String,
        child_session_id: String,
    },
    State(SubagentSnapshot),
    /// A child engine event, verbatim. One vocabulary, not two.
    Inner(Box<AgentEvent>),
    Terminal {
        snapshot: SubagentSnapshot,
        outcome: SubagentOutcome,
        usage: BudgetUsage,
    },
    Cleanup(Vec<CleanupEvent>),
    ApprovalWithdrawn { request_id: String },
    MessageRouted { request_id: String, text: String },
    MessageRejected {
        request_id: String,
        text: String,
        reason: MessageRejectionReason,
    },
}
```

Three invariants:

1. **Rendering events never drive parent control flow.** The parent FSM does not
   consume a `Subagent` event, matching the protocol rule for `TextChunk` (D10).
   Tool results drive tool completion. Each child charges source usage to the
   shared ceiling synchronously; `Terminal` carries cumulative scoped usage for
   reporting. `SubagentActivityChanged` only wakes the root so the runner
   rereads its authoritative clock.
2. **`Terminal` is emitted after every `Inner` event the child produced**, the
   ordering guarantee `BudgetExhausted` already makes against cancelled
   `ToolResult`s, so a consumer closing a row on `Terminal` has nothing
   dangling.
3. **Child text is coalesced.** The forwarder forwards lifecycle,
   `ToolBatch`/`ToolStarted`/`ToolResult`, `StreamUsage`, `ApprovalRequested`,
   and `Error` events live, and buffers `TextChunk`/`ReasoningChunk` into a
   per-child ring. Child budget disposition and cumulative usage are reported
   by the supervisor-owned `Terminal`; `PromptTurnComplete`,
   `PromptTurnCancelled`, and actor `BudgetExhausted` events are not forwarded
   as inner events. The parent event channel is a bounded `mpsc`, and several
   children streaming tokens through one repaint loop would backpressure the
   children's provider streams.

### Rendering reuses renderers, not the event handler

- The *pure renderers* — `toolview.rs`, markdown, the diff presenter — read a
  name, args, output, and a theme. Reusable for a child's events verbatim, and a
  parallel child-event vocabulary would mean teaching `toolview.rs` two
  languages for one thing.
- The *event handler* is **not** reusable. `Screen::on_event`
  (`pluto-cli/src/ui/screen/agent.rs:42`) mutates root state throughout:
  `tokens.record_usage` moves the root context meter, `modals.set_approval`
  replaces the single-slot root approval modal, `on_prompt_turn_complete`
  unlocks the composer, and `update_plan` results replace the root task list.
  Feeding child events through it would unlock the composer while the parent
  works and let a child overwrite the root's plan.

```rust
struct SubagentView {
    status: SubagentStatus,
    title: String,
    rows: BoundedRows,          // keyed (SubagentId, ToolCallId)
    plan: Option<PlanReport>,
    outcome: Option<SubagentOutcome>, // loaded separately when expanded
    tokens: TokenTotals,        // spend, not root context occupancy
    ring: TextRing,
    approvals: Vec<PendingApproval>,
}
```

**Tool call ids are scoped.** Rows key on `(SubagentId, ToolCallId)`.
Provider-assigned ids are not unique across runners, and a collision would merge
a child's row into the root's.

Each restored root assistant row carries its `MessageId`, and its tool
rows key on `(MessageId, ToolCallId)`. The live `Spawned` event carries
the same `ToolCallOccurrence` persisted at registration; the UI maps that
occurrence to the emitted `SubagentId` and attaches the child to the exact root
row. Live root `ToolBatch`/row metadata also carries the issuing
`MessageId` from dispatch, so this join works before transcript restore.
A cancelled or generic delegate tool result is never needed to recover the live
association.

**Child tokens do not move the root context meter.** The meter reports how full
the root conversation's window is; a child's tokens are spend, not occupancy.

## The user's surface

No commands. Everything the user needs is ambient or keyboard-driven:

- **Progress.** One status-band row per live child: ordinal, agent, title, tool
  count, token count, elapsed, and a status that distinguishes `Working`,
  `WaitingApproval`, `WaitingWriter`, and `Cancelling` — a child blocked on a
  human, one waiting for a write lease, and one being stopped need different
  responses. A `Finished` child leaves the live band and remains inspectable in
  the transcript.
- **Inspection.** Each `delegate` call renders an expandable transcript row,
  opened with the existing keyboard affordance, showing the child's nested tool
  rows, its plan, and its outcome. `subagent_status` returns only the terminal
  status; expansion and `subagent_result` load the bounded outcome separately.
  Rows persist in the session transcript, so a finished child stays inspectable
  after a resume without any command.
- **Approval.** A child's host-bound call surfaces as
  `Subagent { Inner(ApprovalRequested) }`; the prompt names the requesting child
  and the decision routes back by `(SubagentId, request_id)`. The retained batch
  stays in the *child's* `AwaitingApproval`, so the approval applies to the
  exact arguments shown. The queue is keyed by that pair, because two children
  asking at once is ordinary and a single-slot overlay would drop one. A child
  cancelled with an approval pending has its request withdrawn, and a decision
  routed to a finished child is discarded rather than faulting.
- **Interruption.** With no child selected, Esc cancels the root operation,
  which cancels operation-owned children through `finalize_operation`.
  Detached children survive and remain individually cancellable from their
  visible selected row.

### Approval scope is shared, and that is a mechanism change

`AgentRunner::session_grants` is **per runner**. An `AllowSession` grant given on
a child's command would therefore cover that child alone, and the next child
would ask again for the same command — while the user believed they had answered
for the session.

The user's "this session" means the Pluto session. So **session grants are
shared across the root and every child of that session**, behind one `Arc`
rather than constructed per runner.

**Workspace grants also need one shared handle.** `workspace_grants` is a
per-runner `RwLock<Vec<PermissionRule>>`
(`agent/runner.rs:329`), loaded from the store once at `run_loop` entry
(`runner.rs:1088`) and updated only by that runner's own writes. An
`AllowWorkspace` grant approved in a child would update that child's mirror
alone, leaving the root and siblings to ask again for a command the user already
approved.

So both caches move behind **one handle per supervised session**, cloned into
every child runner, with a write by any runner updating the shared mirror so
siblings see it immediately.

Cross-process staleness is unchanged and still bounded by the same argument as
today: resolution fails closed, so a stale mirror costs at most one extra
prompt. That is the limit of the claim — within a session, grants are coherent;
across processes, they are eventually coherent at the next load.

## Limits

- **Depth 1.** A child receives none of the five tools, and the names are
  excluded from its `ToolFilter`, which `run_loop` enforces — not merely absent
  from a schema.
- **Four concurrent**, with a typed `ConcurrencyLimit` naming the limit and the
  live count rather than an invisible queue.
- **Approval stays with the frontend.** The interactive TUI and ACP expose
  operation-owned delegation with their existing human approval flows. The
  TUI also supports `Detached`, with selected-child cancellation available.
  ACP and headless keep `Detached` unsupported; headless also denies host-bound
  calls because it has no trusted human channel.

## Persistence

SQL migration `00000000000004_message_timestamps.sql` adds nullable message
timestamps. It remains byte-for-byte unchanged. Migration
`00000000000005_subagents.sql` adds child session metadata and the subagent
result table. Migration `00000000000006_completion_notices.sql` backfills
stable Detached notice ids and adds the pending-notice index. SQLx's migrator
tracks applied files, with no separate `schema_meta` version counter. Headless
records use `pluto.events/v5`.

The parent message that issued `delegate` is durable before its tool calls are
dispatched. Give that occurrence a stable key:

```rust
pub struct ToolCallOccurrence {
    pub parent_session_id: String,
    pub issuing_message_id: MessageId,
    pub call_id: ToolCallId,
}
```

`store::MessageId` and `store::IdentifiedHistoryEntry` already provide the
database row identity and wrapper. `load_entries_span` already returns
identified rows; Phase 0b adds the missing identified append and full-transcript
read facades, reusing those types and making existing `save_message` and
`load_entries` delegate to them. Callers that do not need identities discard
them at the facade, while provider-facing `Message` shape and payload stay
unchanged; database IDs never enter provider messages. In Phase 1, the
persisted assistant response's `MessageId` travels through
`LlmCompleted` and dispatch. The runner attaches an immutable
`ToolCallOccurrence` to each individual tool invocation and the `delegate`
handler copies it into `SpawnRequest`; do not write per-call metadata into a
shared mutable `ExecutionContext` used by concurrent calls.

The supervisor validates the occurrence against storage: the identified row
belongs to `parent_session_id`, is an assistant message, and contains this
`ToolCallId`. Registration writes the child row and occurrence association in
one transaction before starting its runner. The unique occurrence key makes a
replayed `delegate` resolve to its already-associated child instead of starting
a second runner. UI restoration joins a delegate tool row to its child by the
exact `(parent_session_id, issuing_message_id, call_id)` tuple, including when
an awaited tool result was cancelled or generic and contains no child ID. Never
match on prompt, agent, title, or `call_id` alone; providers can reuse a call ID
in a later message, and concurrent calls can otherwise collide.

```sql
ALTER TABLE sessions ADD COLUMN parent_session_id TEXT;  -- NULL = root
ALTER TABLE sessions ADD COLUMN subagent_id TEXT;

CREATE TABLE subagents (
  id TEXT PRIMARY KEY, parent_session_id TEXT NOT NULL,
  child_session_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
  issuing_message_id INTEGER NOT NULL, delegate_call_id TEXT NOT NULL,
  operation_id TEXT,                   -- NULL for detached
  agent TEXT NOT NULL, model TEXT NOT NULL, mode TEXT NOT NULL,
  prompt TEXT NOT NULL, title TEXT NOT NULL,
  status TEXT NOT NULL, outcome TEXT,
  input_tokens INTEGER, output_tokens INTEGER,
  started_at INTEGER NOT NULL, ended_at INTEGER, retired_at INTEGER,
  notice_id TEXT, notified_at INTEGER, -- completion-notice identity and delivery timestamp
  UNIQUE (parent_session_id, ordinal),
  UNIQUE (parent_session_id, issuing_message_id, delegate_call_id)
);
```

A separate table rather than inferring from `sessions`, because a subagent has a
*result*, and `subagent_status` must answer without loading transcripts.

Two traps to handle in the same change:

1. **`SessionSelector::LatestIn(workspace)` must exclude child sessions**, or
   plain `pluto` resumes a subagent's transcript — a confusing bug to diagnose
   from the symptom. Same for `list_sessions` feeding `/resume`.
2. **Boot reconciliation covers `subagents` rows.** Startup already reconciles
   stale `AwaitingLlm`/`AwaitingApproval`/`ExecutingTools` with `ProcessEnded`
   before transcript restoration. Nonterminal rows left `running`, and rows
   marked `finalization_failed`, must be reconciled as interrupted in that pass.

## Phasing

| Phase | Content | Gate |
|---|---|---|
| **0a** | Independent write-safety work: existing-file `write_file` overwrite revision checks, `WriterId` attribution, and bounded acquisition at the two `mutation_lock` sites | Passed by review-correction deep gate (2026-10-09) |
| **0b** | `OperationId` and `ExecutionContext::child()`; identified message append and full-transcript read facades reusing `store::MessageId` and `IdentifiedHistoryEntry`; migration `00000000000005_subagents.sql` with `issuing_message_id`/`delegate_call_id` occurrence columns and completion-notice identity/delivery-timestamp columns introduced here and used by Phase 2 (`NoticeId` and `notified_at`); `InterruptionCause::Killed`; actor-side message routing, both `preempts_budget` and `survives_cleanup` classification, and cleanup-side rejection; shared session grants; child exclusion from `LatestIn` and `list_sessions`; boot reconciliation | Passed by review-correction deep gate (2026-10-09) |
| **1** | `SubagentSupervisor` with `OperationId` ownership, atomic admission close, and `take`-based pending-message registry; `SubagentHost`, `SubagentCleanup`, and `CleanupReport`; one-run actor with one internal seed prompt, closed external prompt admission, terminal proposal, exit, and queued-message rejection; per-call `ToolCallOccurrence` propagation into `SpawnRequest`, atomic child/occurrence registration, and exact transcript-row restoration; one retained supervisor-owned finalizer per child shared by completion, cancel, cleanup, budget/fault, and shutdown; bounded join/drain, `CleanupIncomplete` states, retained contexts/ownership/slot until tracked mutations settle, one conditional terminal commit and one publication; `finalize_operation` on operation endings including normal completion, with session shutdown as another finalizer caller; five delegation tools with per-id batch error buckets; bounded status and outcome projections; `SharedTokenCeiling` charging and authoritative per-operation activity clock/wake; `shutdown_all` then `drain_retained` in all three frontend shutdown paths; coalesced `AgentEvent::Subagent` forwarding, depth-1 `ToolFilter` gate, concurrency limit, retirement and monotonic ordinals, approval queue/withdrawal/`DelegationCapability`, status-band and expandable transcript rows, selected-child Esc cancellation, and normal-completion cleanup notice | Passed by review-correction deep gate (2026-10-09) |
| **2** | `Detached` with selected-row cancellation and a visible target; stable `NoticeId`; migration `00000000000006_completion_notices.sql`; transactional `insert_completion_notice`; bounded pending-notice enumeration and insertion at root request boundaries; `DetachedUnavailable` in headless at the schema, tool-adapter, and supervisor-host boundaries | Passed by review-correction deep gate (2026-10-09) |
| **3** | Events v5 (`subagent_spawned`/`subagent_terminal`, optional `subagent_id`/`parent_session_id` on scoped records); ACP nested `tool_call_update` mapping with operation-owned delegation; TUI `Detached`; `ARCHITECTURE.md` and `AGENTS_AUTHORING.md` | Passed by review-correction deep gate (2026-10-09) |

Phase 2's Detached completion notice uses a stable `NoticeId`; child
finalization leaves a pending notice. At the next root model-request boundary,
insertion and the `notified_at` update commit together so an ambiguous retry
can distinguish `Delivered` from `AlreadyDelivered`:

```rust
pub enum DeliveryOutcome { Delivered, AlreadyDelivered }

pub async fn insert_completion_notice(
    &self,
    session_id: &str,
    notice_id: &NoticeId,
    message: Message,
) -> Result<DeliveryOutcome, HistoryError>;
```

This transaction applies only to Detached completion notices. The Phase 1
normal-completion cleanup notice for cancelled operation-owned children is an
ordinary user-facing event, not a report insertion.

Phase 1 is deliberately the whole operation-owned story. A phase that spawns
children without collection, cancellation, approval routing, or a cancellation
tree is not shippable in isolation.

## Tests

Each drives the real entry point rather than asserting a predicate, and names
the mutation that must make it fail. Mutations are drawn from the code — lock
ordering, acquisition placement, guard ownership, admission timing, delivery
bookkeeping — not only from defects already understood.

**Orchestration, end to end**

- **Delegate parallel, continue, message, collect, cancel the rest.** One
  operation: three `spawn` children, the parent continues its own tool work,
  `subagent_send` to one, `subagent_result { mode: "any" }`, then
  `subagent_cancel` on the remainder. Use settled-mutation fixtures and assert
  every child finalized, the parent's history holds one `Role::Tool` per
  collection, the cancelled children carry partial outcomes, and the operation
  ends with no live child. Mock model, and repeated under tmux for the rendering.
- **A parent that finishes without collecting loses the work visibly.** The
  mock-HTTP run starts one held child, then has the root reply without
  collecting. Assert the child is cancelled and finalized, no child request
  resumes, and normal-completion progress reports one settled leftover.
  Mutation: omit normal completion from `finalize_operation`'s callers. This is
  the safety net for the explicit-collection rule, so it asserts the notice
  rather than only the cancellation.
- **`ready` returns without waiting**; `any` returns on first completion; `all`
  waits for every id. Three cases, one per mode.
- **A timeout stops the waiter, not the child.** Assert `timed_out: true`, the
  child still `Working`, and a later call collecting its outcome. Mutation:
  cancel the child on timeout.
- **Concurrent collection is a pure read.** Two `subagent_result` calls on one
  id in one batch both return the outcome. Mutation: mark the outcome consumed
  on first read.

**Contracts**

- **A child accepts only its internal seed prompt.** Drive the actor through its
  terminal boundary, race an external message against retirement, then exercise
  `Idle` and `Faulted` restart paths. Assert the child exits after one run,
  queued messages resolve through the single resolver, and no provider request
  starts for a second operation. The supervisor's finished check is only the
  fast path.
- **`send` to a finished child errors and does not restart it.** Assert
  `SubagentFinished`, and that the child's session gained no message and
  dispatched no request. Mutation: route a finished child's message as a prompt.
- **A send between completion and observed retirement does not start a second
  operation.** Deliver it after the child's terminal boundary but before the
  supervisor has retired it. Assert `SubagentFinished`, exactly one operation in
  the child's history, and no provider request. Mutation: rely on the
  supervisor's finished check alone — the actor must then accept it in `Idle`
  and the second operation becomes observable. This is the race the one-run
  mode exists for, so it drives both sides concurrently rather than asserting on
  a flag.
- **`cancel` on a finished child is benign**, reporting `AlreadyFinished`.
- **Cancellation IDs have a preflight bound.** Through `execute_call`, reject
  empty and over-`MAX_CANCEL_IDS` raw lists with
  `InvalidCancelIdCount { requested, max }` before per-child work. Include
  duplicate IDs in the over-limit raw-length case. Mutation: de-duplicate first
  or begin cancelling before validating the raw count.
- **Another session's child is `UnknownSubagent`**, indistinguishable from a
  nonexistent id. Mutation: return a distinct not-owned error.
- **`ConcurrencyLimit` is enforced at the real `delegate` entrypoint.** Fill the
  live limit, call the registered tool, and assert its typed payload reports
  `live` and `max`; no extra runner is constructed, no child session row is
  inserted, and no provider request starts. Mutation: check capacity after
  child construction or persistence.
- **Result ids have an independent bound across live and retired rows.** Query
  four live and three retired ids together. Through `execute_call`, reject an
  empty list and a list over `MAX_RESULT_IDS` with
  `InvalidResultIdCount { requested, max }`. Mutation: tie the query limit to
  `max_concurrent` or rely on schema bounds without runtime validation.
- **A cancellation batch preserves successes around one failed child.** Through
  the registered tool, request children that finalize as `Cancelled`, `Killed`,
  and `AlreadyFinished`, plus one injected finalization failure. Assert every
  valid child was attempted, each success keeps its ID, the failure appears in
  the same JSON result with its ID and `Persistence` code, and `Tool::execute`
  returns `Ok(ToolOutput)` that reaches `Role::Tool`. The failed row is marked
  for reconciliation when possible, or remains boot-reconcilable if marker
  persistence also fails. Also inject host loss after one durable success;
  preserve that success and return per-id `HostGone` for remaining IDs.
  Mutation: restore fail-fast `?`/`try_join_all` or return outer `Err` after
  host loss discards an established result.
- **Result batches preserve every bucket and wait only on valid pending ids.**
  Mix unknown and another-session ids with a valid completed child, a pending
  child, and an injected per-child store-read failure. Assert IDs land once in
  `finished`, `pending`, or `failed`, no unknown id is pending, and failures are
  not subscribed as wait dependencies. Cover `ready`, `any`, `all`, and timeout
  with mixed failures; assert an all-failed request returns immediately with
  `timed_out: false`, while a real timeout preserves `finished` and `failed`
  and lists only actual pending ids. Mutation: fail fast on the first unknown
  or store error.
- **Result timeouts are validated before collection for every mode.** Through
  `ToolRegistry::execute_call_at`, assert an over-limit value returns typed
  `InvalidTimeout` for `ready`, `any`, and `all` without calling the host; a
  ready timeout at the maximum is normalized away, while `any` forwards zero
  and `all` forwards the maximum. Mutations: restore the ready validation bypass
  and change the inclusive maximum comparison from `>` to `>=`.
- **Explicit status batches retain valid snapshots.** Mix valid ids with an
  unknown and another-session id. Assert successful snapshots remain in
  `subagents` and both errors are ID-keyed in `failed`. Mutation: return the
  first lookup error as a whole-call failure.
- **Whole-call failures happen before batch side effects.** At `execute_call`,
  test `HostGone` before processing plus `InvalidResultIdCount` and
  `InvalidCancelIdCount` for invalid result/cancel arguments; assert the outer
  tool error and no per-child lookup, subscription, cancellation, or partial
  result. Mutation: defer host or count validation until after beginning a
  per-child lookup or cancellation.
- **Ordinals are never accepted as tool arguments.** Assert a call passing an
  ordinal-shaped string fails validation. Mutation: accept ordinals as ids.

**Ownership**

- **Normal completion stops settled operation-owned children, with a notice.**
  Assert each is cancelled and finalized and the user is told. Mutation: omit
  normal completion from `finalize_operation`'s callers — the orphan must then
  be observed.
- **Detached children survive cancellation; operation-owned do not.** One of
  each, then Esc. Assert exactly one `Terminal(Cancelled)` and the other still
  `Working`.
- **Cancellation between child creation and ownership registration still cleans
  up.** Cancel while the supervisor is mid-registration. Mutation: take the
  admission snapshot without the lock.
- **A tool task cannot spawn past the admission close.** Assert
  `OperationClosed` and no child outliving cleanup. Mutation: order admission
  closing after the tool halt.
- **An aborted waiter does not leak its child.** Mutation: remove
  `close_and_cancel` from `finalize_operation`.
- **Failed child finalization is reported, not swallowed.** Assert the parent
  still finalizes, `Cleanup` carries `FinalizationFailed`, no clean
  terminal result is returned, and marking `finalization_failed` is attempted.
  When the store rejects that marker too, assert the marker failure is logged
  and the remaining `running` row is boot-reconcilable. Mutation: emit a clean
  terminal result or overwrite recoverable `ExecutingTools` with `Faulted`.
- **Permanent finalization failure retires only after a confirmed checkpoint.**
  With real SQLite triggers rejecting terminal writes and then the recovery
  marker, assert the owner retains capacity while the checkpoint remains
  rejected. After the marker becomes writable and retirement is confirmed,
  assert cancel/retry observers return `Persistence`, the owner retires, a new
  child is admitted, and no fabricated `Terminal` event appears. Resume the
  root twice and assert one durable interruption and terminal reconciliation.
  Keep marker rejection through a capped checkpoint retry and verify the eighth
  terminal failure remains the published source, the owner stays retained, and
  no ninth terminal attempt runs. A real provider report above SQLite's token range
  exercises the deterministic history error; rerunning that same owner test
  with a temporary one-byte outcome limit verifies `bounded()` errors take the
  same policy. At the store checkpoint boundary, verify that row absence
  confirms retirement. Reserve a retry command permit before retirement, send
  it after the owner-retired signal, and
  assert the closed receiver drains it with `Persistence`. Mutations: remove the
  attempt cap, ignore checkpoint errors, include terminal rows in the marker
  update's live-only status filter, trust affected-row count after a trigger
  rewrites status, or replace the closed-receiver drain with `try_recv` until
  empty.
- **A bounded abort remains visible after successful Killed finalization.**
  With tracked writes settled within the drain bound, assert `Aborted` is
  surfaced, the durable row remains `Killed` across resume, and it is not
  overwritten with `finalization_failed`.
- **One finalizer owns every terminal cause.** Race normal completion, two
  cancels, operation cleanup, and session shutdown behind one barrier. Assert
  one owner performs join/escalation, mutation drain, terminal history and row
  writes, and one `Terminal` publication. Cancel one waiting caller while the
  owner is blocked; the other callers and owner still progress, with no duplicate
  writes or orphaned contexts. Mutation: let each caller start its own finalizer
  or make caller cancellation abort the owner.
- **A mutation outlives both bounded waits without releasing its child.** Hold a
  real tracked `COMMIT` beyond `SUBAGENT_JOIN_TIMEOUT` and
  `SUBAGENT_DRAIN_TIMEOUT`. Exercise `subagent_cancel`, operation cleanup, and
  TUI `RuntimeSession`, headless `pluto run`, and ACP shutdown paths. Assert
  bounded responses report `CleanupIncomplete`, no terminal outcome row/event is published, the
  child stays `Cancelling` and occupies its slot, `subagent_result` keeps it in
  `pending`, `subagent_status` exposes pending cleanup, `send` returns
  `SubagentStopping`, and a sibling proceeds. Then release the commit; assert
  final `changed_files` includes its path, one durable terminal outcome/event
  eventually appears, and the slot is released.
  Mutation: finalize before mutation settlement, reset the deadline on a retry,
  or drop the retained owner after the bounded response.
- **Slow finalization remains bounded and retries one ambiguous commit.** Hold a
  history/outcome store write past the overall stop-plus-drain deadline; assert
  each bounded observer returns within its contract while the owner remains
  retained. `drain_retained` reports `FinalizationPending` if its observation
  deadline expires while that owner is still active. Then make the commit
  durable but lose its acknowledgement. Assert
  the same owner rereads the conditional row, there is one durable outcome and
  one publication claim, and no second terminal write. Repeat with the event
  channel closed: shared completion still observes the durable outcome, the
  lost delivery is logged, and finalization is not rerun. Mutation: let a
  caller wait past the fixed deadline or treat an ambiguous commit as permission
  to overwrite/re-publish.
- **All five terminal outcomes follow their one durable writer.** Exercise
  normal completion, user cancellation, bounded kill, actor/infrastructure
  fault, and budget exhaustion with settled tracked writes. Assert child
  history is finalized first, then the outcome row commits before the clean
  terminal event; mutate any competing writer or reorder the event to fail.

**Writes**

- **A stale overwrite is refused.** Two writers read a path, the first commits,
  the second issues a default `write_file` overwrite with no `expected_sha256`.
  Mutation: restore the pre-0a bypass for a missing `expected_sha256`; this
  regression must reject that mutation.
- **Read-ledger isolation.** Parent reads `a.rs`, child edits it unread; refused.
  Mutation: share the ledger in `child()`.
- **`changed_files` attributes a tracked write to the child that made it.**
  Root and child each edit a different path, child edits a third the root also
  edited. Assert the child's `tracked` holds its two, `shared` holds the third,
  and the root's entry is not attributed to the child. Mutation: drop `writers`
  and return every ledger path — the collapsed shared entry must then appear in
  both.
- **`untracked_writes_possible` is set from capability, not observation.** A
  child holding `bash` that writes only through `edit_file` must still report
  it. Mutation: set it from whether a `bash` call ran.
- **`truncated` is set when the ledger hits `MAX_TRACKED_PATHS`.** Mutation:
  report a complete list regardless.
- **Contention names the holder and stays bounded.** Cover both mutation tools,
  cancellation, independent paths, one deadline across a sorted multi-file
  acquisition, and guard ownership after the async wrapper is aborted. Mutation:
  restore unbounded waiting or grant a free path after the batch deadline.
- **Cancelling one child leaves sibling and parent writes running.** Mutation:
  share one `MutationSupervisor` in `child()`.
- **A guard survives an aborted async wrapper.** Mutation: hold it in the async
  wrapper rather than the blocking closure.

**Budget**

- **The ceiling gates the child, not the parent's inbox.** Stall the parent's
  input processing and let a fast child issue requests. Mutation: enforce only
  on the parent's fold.
- **Charging is not doubled.** Assert `spent` equals the child's reported usage.
  Mutation: charge in the parent's fold as well.
- **Root spend reaches the same ceiling.** Mutation: give the root its own
  counter.
- **A provider omitting usage warns rather than undercounting silently.**
- **Concurrent overshoot is bounded by admitted request count.** Synchronize
  one admitted root request and one admitted request from each of
  `max_concurrent` operation-owned children before any completes; then report
  their usage. Assert total spend is bounded by the configured limit plus the
  reported usage of those at most one in-flight request per participant, and
  that no runner is admitted again after exhaustion. This proves a request-count
  bound without assuming a request-size reservation. Mutation: omit the root
  from the bound or let a runner admit a second request before charging.
- **Root-only overshoot is one admitted request.** With no children, admit one
  root request below the limit, report usage that crosses it, and assert the
  excess is no greater than that request's reported usage and the root cannot
  admit another request. Mutation: omit the post-charge ceiling check.
- **Token exhaustion during delegation finalizes active child work.** Exhaust
  the shared ceiling while an operation-owned child has active tool work whose
  tracked mutations settle within the bounded drain. Assert admission closes,
  the child and its tool work are cancelled and joined, partial output is
  finalized, and no operation-owned child remains live. Mutation: omit child
  cancellation or the join of active tool work from finalization.
- **Only actual waiter suspension pauses root tool work.** Use `delegate`
  construction before a child exists and `subagent_result` outcome loading and
  persistence before or after a wait; assert those intervals count. Suspend the
  waiter and assert its dependency, rather than the tool name, determines the
  pause. Mutation: pause a whole `subagent_result` call based on its name.
- **The operation clock counts the union of real work.** With Tokio's paused
  clock, cover overlapping active siblings counted once, an `AwaitingApproval`
  root with a working child, operation-owned children outside a waiter's ids,
  and a detached child subscribed by more than one waiting operation. Also
  finish a child and drop a waiter, then assert neither leaves stale activity.
  Mutation: sum child elapsed durations or omit a membership update.
- **Approval pauses survive stale and delayed wakes without a renderer.** Use
  Tokio's paused clock, engine only: before the deadline, source a child
  transition to `WaitingApproval`; hold its invalidation wake past the old
  deadline. Assert that the old deadline does not exhaust and approval time is
  excluded. Source a resume, delay that wake, advance time, and assert resumed
  work is included before delivery; exhaust only after the remaining actual
  work. Deliver
  duplicate, out-of-order, unrelated, and old-`OperationId` wakes and assert no
  regression. Mutation: account time at wake receipt or trust the captured
  deadline.

**Messaging**

- **A send to a child changing phase is never dropped.** Mutation: observe phase
  outside the actor and route on it.
- **A message during cancellation cleanup is answered**, by the cleanup itself.
  Mutation: restore the log-only drop.
- **A message rejected by cancellation does not subsequently execute.** Assert
  the rejection is the only resolution, and the text never enters history or
  dispatches a request. Mutation: add it to `survives_cleanup`.
- **A message at an expired deadline is answered, not swallowed.** Mutation:
  classify the message/steer arm false in the exhaustive `preempts_budget`
  match — this and the previous test fail under opposite mutations, which pins
  the split predicate in place.
- **A delayed forward followed by a forced abort publishes once.** Hold the
  forwarder, kill the child, release. Mutation: emit the actor's ack directly,
  or replace `take` with read-then-remove.

**UI isolation**

- **A child completing leaves the parent's composer locked.** Mutation: route
  child events through `Screen::on_event`.
- **Children's plans are independent of each other and of the root.** Mutation:
  share the root `PlanLedger`.
- **Child usage does not move the root context meter.** Mutation: call
  `tokens.record_usage` for child usage.
- **Colliding tool-call ids do not merge rows.** Mutation: key on the bare
  `ToolCallId`.
- **Simultaneous child approvals both reach the user**, and resolving one does
  not resolve the other. Mutation: single-slot overlay.
- **A killed child's pending approval is withdrawn**, and a later decision is
  discarded rather than faulting.
- **An `AllowSession` grant from one child covers the next.** Mutation:
  construct `session_grants` per runner.
- **An `AllowWorkspace` grant from one child covers the root and siblings
  immediately**, without waiting for a reload. Approve for the workspace in
  `#1`, then have the root and `#2` issue matching commands. Assert neither is
  asked. Mutation: keep `workspace_grants` per runner as it is today — both must
  then re-prompt, which is the current behavior and why this test fails against
  it.

**Persistence and lifecycle**

- **A finished child's outcome is retrievable after a resume**, through
  `subagent_result` in a new process. Mutation: delete the row on retirement.
- **A delegate row restores by its durable occurrence.** Dispatch two concurrent
  delegates with identical agent, prompt, and title under one issuing message;
  reuse `call_1` under a later issuing message. Crash after each child is
  registered but before the awaited tool result is saved, then resume. Assert
  each transcript row nests exactly its associated child and each occurrence
  has exactly one child. Mutation: key only by `call_id` or infer from prompt,
  agent, or title.
- **Ordinals are never reused**, across a restart too. Mutation: allocate from a
  live-children count.
- **Status pages are bounded and resume without skipping or repeating rows.**
  Create more than 32 retired children, fetch pages through registered
  `execute_call` and the real paged store query, restart between pages, and
  include per-row failures plus a child arriving after the first page's
  high-water mark. Assert failures consume page slots,
  cursors advance over them, and the new row belongs to a later listing. Also
  reject empty/over-limit raw explicit IDs (including duplicate padding), mixed
  `ids`/cursor arguments, invalid limits, and malformed or foreign-root cursors
  at the tool/store boundary. Assert each serialized
  response is at most 40 KiB and an oversized snapshot becomes a bounded
  per-ID failure without losing cursor progress. Mutation: load all rows before
  truncating or advance the cursor only over successful snapshots.
- **Outcomes fit their byte budget without inventing paths.** Drive awaited
  `delegate`, `subagent_result`, and the terminal event with huge Unicode and
  JSON-escaped verification/unresolved text and path inventories. Assert each
  compact serialized outcome is at most 16 KiB, explicit truncation fields and
  visible markers report omissions, canonical paths are omitted whole,
  `shared` remains a subset of `tracked`, and all three surfaces carry the same
  projection. Assert `subagent_status` has no report body and a maximum 32-id
  result remains finite with bounded failure messages. Mutation: cap only
  `summary` or measure pre-escaped source strings.
- **Child sessions are excluded from `LatestIn`.** Cross-process, end-to-end.
- **Settled shutdown stops children before draining** in all three frontend
  shutdown paths.
  Assert no write started after the drain returned. Mutation: call
  `drain_retained` first — the reopened tracker must then let a later write
  through. The separate incomplete-drain case covers a blocking write that
  outlives both bounds.
- **Each detached-mode boundary rejects unsupported work.** At the tool
  adapter, drive `ToolRegistry::execute_call_at` with literal
  `"mode":"detached"`, a valid occurrence/operation, and an accepting fake
  host; assert `DetachedUnavailable` and no host call. Mutate away the adapter
  check and this test must fail. At the direct supervisor host, call `spawn`
  with Detached against an unsupported capability; assert no runner is created
  and no row is stored. Mutate away that guard and this test must fail. Finally,
  the headless HTTP test asserts schema omission, rejection, and no spawned
  event; removing both runtime gates must make that end-to-end assertion fail.
- **Notice delivery is durable and idempotent** (Phase 2). Crash before the
  transaction commits: the retry returns `Delivered` and history holds exactly
  one notice. Crash after a successful commit with the acknowledgement lost: the
  retry returns `AlreadyDelivered`, still exactly one. Mutation: split into two
  commits — one ordering duplicates, the other loses.
- **A full notice queue defers without losing or blocking finalization**
  (Phase 2). Mutation: make finalization await queue capacity.
- **JSON key ordering.** Tool arguments and outcomes round-trip through
  `serde_json` into history, so the `preserve_order` feature-unification trap in
  `AGENTS.md` applies. Sort keys explicitly and verify under
  `cargo test --workspace`; `-p pluto-engine` will agree with the wrong code.

## Decided

- **Explicit collection is required** (see "Ownership"). The parent calls
  `subagent_result` before finishing; cancellation of leftovers at normal
  completion is the safety net. Auto-holding the operation open was rejected
  because children would complete after the parent's final reply, where their
  results cannot be incorporated.
- **`Detached` requires a visible selected-row cancel target.** The TUI
  provides it; ACP and headless keep Detached unsupported. Second-Esc
  escalation is rejected.
- **`Untracked` write capability is allowed**; the conflict guarantee is stated
  at its real width instead.

## Unresolved product decisions

1. **Session-level token budget.** Out of scope by decision, recorded because
   two limitations point at it: detached children would be charged to no
   operation, and `max_total_tokens` defaults to `None`, so enforcement is inert
   out of the box.
2. **Whether to converge the root runner's `prompt`/`steer` onto the message
   input.** The actor-side routing is the better primitive and makes
   dropped-prompt-while-busy impossible. Deliberately not done here, to keep
   this change off the root path.

These remain unresolved product decisions outside this completed scope.
