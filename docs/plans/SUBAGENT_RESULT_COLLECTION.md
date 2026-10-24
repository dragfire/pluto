# Operation-scoped subagent result collection

> **Status: IMPLEMENTED.** `subagent_result` accepts omitted `ids` and pages
> through the active operation's durable rows, as specified below; explicit-ID
> collection is unchanged. See [the completed subagent plan](done/SUBAGENTS.md)
> for the surrounding design. Where the text below says "proposed", it records
> the decision as it was made, not unshipped work. Implementation choices the
> design left open:
>
> - Cursors are `sr1_<scope>_<after>_<high-water>`, where `<scope>` is a
>   truncated SHA-256 over the root session, `OperationId`, and runtime key,
>   and the numbers are canonical signed decimals. `_` separates fields
>   because the tool's cursor alphabet is alphanumerics, `-`, and `_`.
> - New typed errors are `InvalidResultScope`, `InvalidResultPageLimit`, and
>   `InvalidResultCursor`. Rejected limits include values above `u8`.
> - The runtime key is `rk_` plus 32 lowercase hex digits from the OS entropy
>   source, generated when the supervisor is built; failure is
>   `RuntimeError::RuntimeKey`. Migration `00000000000007_subagent_runtime_key.sql`
>   adds the nullable `subagents.runtime_key` column and nothing else.
> - `ResultRequest` carries `ResultScope`; `ResultSet` carries an optional
>   `ResultPage` that is present exactly for page requests.

## Problem and boundary

After `spawn`, a model must learn each child ID and pass it back to
`subagent_result`. A frontend-only progress warning after the final answer does
not teach the model to retrieve those reports. Omitted-ID collection should let
the model page through outcomes explicitly, through the existing tool result
path. It does not inject report bodies asynchronously, change completion
policy, or add user configuration.

The authoritative source must be durable rows for the current operation. The
supervisor's live `OperationEntry.children` set is bounded by the four-child
live limit and removes IDs on retirement, so it cannot enumerate awaited,
retired, or completed children. The database keeps those records after actor
retirement and across resume.

## Tool contract

The mode remains explicit and required; there is no default mode.

```text
subagent_result {
    ids?: Vec<SubagentId>,       // explicit root-session-wide lookup
    cursor?: String,             // opaque continuation; page scope only
    limit?: u8,                  // 1..=32, default MAX_RESULT_IDS
    mode: ResultMode,             // required: ready | any | all
    timeout_secs?: u32,
}
```

`ids` selects explicit-ID scope. When `ids` is omitted, `cursor` and `limit`
select a page from the current operation. Explicit IDs cannot be combined with
either paging argument; reject the whole call with typed
`InvalidResultScope`, mirroring `InvalidStatusScope`. An explicitly supplied
empty ID list remains `InvalidResultIdCount`. A malformed or foreign cursor is
a typed whole-call error. A supplied page limit is in `1..=MAX_RESULT_IDS`;
cursor text remains bounded and opaque, and is bound to its root and operation
scope.

The provider-neutral engine request should carry a closed scope value rather
than make each adapter infer intent from optional fields:

```rust
pub enum ResultScope {
    Ids { ids: Vec<SubagentId> },
    OperationPage { cursor: Option<String>, limit: Option<u8> },
}
```

The tool adapter validates and constructs the scope; `Arc<dyn SubagentHost>` carries
it to the supervisor. The domain/store boundary chooses rows. SQLite SQL and
cursor encoding stay inside their existing adapters. Frontends continue to use
the registered tool and ordinary tool-result/event flow.

Explicit IDs keep their current root-session-wide meaning: they can retrieve a
detached child or a child from a prior operation or resumed runtime. They do
not acquire operation-page filtering. Explicit `ready` keeps its current
occurrence requirement and optional `OperationId`; explicit `any` and `all`
retain their active-operation requirement.

Omitted-ID scope requires an active `OperationId`, including for `ready`.
`ready` returns current finished outcomes, bare pending IDs, and per-row
failures immediately. It carries no activity states. `subagent_status` remains
the way to learn `Working`, `WaitingApproval`, `WaitingWriter`, or `Cancelling`
and contains no report bodies. `any` waits for one selected outcome; `all` waits
for selected pending children to finish, fail, or time out. Waiting is limited
to IDs on that page and reuses the existing operation waiter behavior. It does
not create an unbounded-waiter mechanism.

`timeout_secs`, when supplied, must remain in `0..=MAX_RESULT_TIMEOUT_SECS` in
every mode. An in-range `ready` timeout is validated and ignored; `any` and
`all` forward the bounded value, including zero and the maximum. Over-limit
values return `InvalidTimeout` before storage or host collection.

Page responses add `next_cursor` and a bounded `failed_rows` bucket for stored
rows without a canonical ID; each entry carries the raw ordinal and a bounded
typed failure. Rows with canonical IDs keep using the existing
`finished`, `pending`, `failed`, and `timed_out` buckets. Every failed row still
consumes one page slot. Explicit-ID responses retain their current shape and
have no page-only fields.

## Durable selection and pagination

Each page comes from rows matching `parent_session_id`, the current
`operation_id`, and the runtime key described below. Detached rows
have `operation_id IS NULL` and are excluded. The explicit `ids` branch remains
root-session-wide.

Reuse the status store's signed raw-ordinal keyset and captured high-water
behavior. Capture `H` as the maximum ordinal among the matching root,
operation, and runtime rows, once before the first wait or response; keep it in
every continuation cursor. The first page uses `after=None`, with no lower
bound predicate, so zero and negative malformed ordinals remain visible. Later
pages select with `ordinal > after AND ordinal <= H ORDER BY ordinal LIMIT
page_size + 1` plus the scope predicates. Fetch at most `page_size + 1` rows,
emit at most `page_size`, and use the extra row to detect whether a continuation
exists; do not materialize all operation rows. `after` and `H` remain signed
raw `i64` values so malformed ordinals can occupy a slot and advance the
cursor. Stored child ordinals remain positive `u16` domain values.

The existing `UNIQUE(parent_session_id, ordinal)` index supports keyset
traversal. Operation and runtime filtering have no index today; the root and
ordinal keyset bounds materialized rows and response size, but scanning
nonmatching rows under one root can grow. A composite index can be considered
later if measurements show filter selectivity is a performance problem; no new
index is required for correctness. New rows receive ordinals above the
captured high-water mark and are excluded from the cursor chain; a fresh
listing captures a new `H`. The opaque cursor reuses the current root-bound
signed position/high-water shape and additionally binds the operation/runtime
scope.

The cursor advances past every selected row, including malformed rows and
valid pending rows. A pending ID can be collected again explicitly. Replaying
a page re-reads durable terminal outcomes; a `ready` page can naturally change
from pending to finished as a child completes. Replaying an explicit-ID request
returns the same durable terminal outcome. Collection never marks rows
consumed. `notice_id` and `notified_at` remain detached completion-notice
delivery fields and are not collection state.
An `all` request applies only to its selected page; following the cursor is
required to inspect an operation's unbounded history. The model can follow
`next_cursor` until it is absent or stop earlier; one bounded response is not a
promise to include every result from a long turn.

Terminal rows return their stored outcome. Running or cancelling rows remain
pending. `finalization_failed` rows remain per-ID persistence failures until
recovery proves a terminal result; they must never be presented as a fabricated
terminal outcome. Malformed rows/IDs are per-row failures and preserve valid
sibling outcomes. If the database page query itself fails before any IDs are
known, return a whole-call typed error, consistent with
[`SUBAGENTS_DESIGN_REVIEW.md` §10.1](../reviews/SUBAGENTS_DESIGN_REVIEW.md#round-ten-preserve-per-child-batch-results).

## Runtime identity

`OperationId` is process-local `op-N`; it is coordination state, not a
cross-restart identity. Persisted `operation_id` provenance can alias when a
new process allocates the same number, including while two runtimes address the
same root session. A query filtered only by root and operation could therefore
include another runtime's rows.

The solution generates one opaque typed runtime key per root runtime from the
OS entropy source, returning a typed initialization error if entropy is
unavailable. A nullable runtime-key column, added through a new additive
migration, persists the key with child rows; `operation_id` and its provenance
are unchanged, and completed rows retain the key. Shipped migrations and their
checksums are not rewritten. Omitted-ID SQL filters by both `operation_id` and
runtime key while retaining the same ordinal keyset. The key does not restore
live ownership after restart.

Legacy rows without a runtime key are excluded from omitted-ID collection, but
remain available through explicit IDs. The alternative—capture a lower ordinal
floor and require an exclusive root runtime—avoids a stored key but depends on
an exclusivity guarantee that process-local `OperationId` does not provide.
The persisted key distinguishes runtime generations while preserving the
existing live `OperationId` APIs.

## Why pages

The live wait set is already limited to at most four children. That is not a
reason to add waiter semantics. The sizing problem is historical: one bounded
outcome can be up to `MAX_OUTCOME_BYTES` (16 KiB), and an operation can retain
an unbounded number of completed rows. A page of at most
`MAX_RESULT_IDS` (32) outcomes therefore has a finite bound of at most
`32 * MAX_OUTCOME_BYTES` plus bounded IDs, failures, cursor, and JSON metadata.
The existing 40 KiB cap is for status responses; it is not a result-response
cap.

| Option | Trade-off |
| --- | --- |
| **Bounded database pages (chosen)** | Covers retired history with bounded responses and materialized rows; root rows scanned can grow when operation/runtime filters are selective, and repeated model calls need cursor handling. |
| One full operation response | Fewer calls, but response size grows with all retained outcomes and has no useful fixed bound. |
| Enumerate live children | Small set, but omits retired children and cannot represent the operation's complete history. |

This gives the model a discoverable path to reports before its final answer,
without background body injection or a frontend-only warning.

## Acceptance and verification plan

- Through the real registry, supervisor, and SQLite history, collect more than
  32 children created by one active operation, including completed/retired and
  awaited children. Page until `next_cursor` is absent; assert every selected
  outcome appears once per traversal and every individual response stays
  within the formula above.
- Capture `H`, wait on a selected pending child, then create a later child in
  the same operation. Assert the saved cursor chain excludes the new ordinal;
  a fresh listing includes it. Verify `ready` does not wait, `any` returns once
  one selected outcome is available, and `all` waits only for its selected
  page.
- Add detached, other-operation, prior-runtime, and current-operation rows
  under the same root. Assert omitted-ID pages include only the current
  operation/runtime and explicit IDs can still retrieve each valid row.
  Specifically create a prior runtime with an `OperationId` that numerically
  overlaps the current runtime to exercise the runtime key.
- Reject missing/closed operation context for omitted IDs even in `ready`;
  reject explicit IDs combined with cursor/limit as `InvalidResultScope`, empty
  IDs as `InvalidResultIdCount`, omitted mode, malformed/foreign cursors, and
  timeout violations in every mode. Assert invalid calls do not query rows or
  create waiters. Verify valid ready timeout normalization and waiting-mode
  forwarding at zero and the maximum.
- Replay a cursor and explicitly collect the same terminal ID twice. Assert
  identical outcomes and no consumed marker or notification-field changes.
- Corrupt one row's payload, another row's ID, and raw ordinals with zero,
  negative, or out-of-domain values while keeping valid siblings. Assert each
  malformed row consumes its ordinal slot, `next_cursor` advances over every
  selected row, valid siblings remain available, and the next page neither
  skips nor repeats rows. Separately make the page query fail before returning
  rows and assert a whole-call error.
- Mutate the SQL keyset boundary (`ordinal > after`) to `>=` and require the
  pagination regression to catch a repeated row. Also mutate the operation or
  runtime predicate and require exclusion coverage to fail.
- Run the real lifecycle/SQLite tests, `cargo fmt --check`, workspace tests,
  and workspace Clippy. The page, scope, replay, and corruption tests live in
  `supervisor/retained_lifecycle_tests/result_collection.rs` (registry,
  supervisor, file-backed SQLite); keyset and scope SQL is also covered in
  `store/sqlite.rs` and tool-boundary validation in `tools/subagent.rs`. Gate
  results are recorded with the change, not in this plan.

Title truncation is a separate deferred wart. The schema advertises
`maxLength: 120`, while runtime handling truncates over-limit title bytes and
adds a visible `...[truncated]` marker; `bounded_raw_text` returns a `String`,
not a boolean. This proposal leaves that behavior and schema unchanged.
