# 07 — Exploration Session

**Source doc:** §20–23, §26, §35, §42 Phase 6 · **Depends on:** 06 · **Deliverable:** a `TaskSession`
that survives across agent tool calls

This is where the stateless operations of 05–06 become an evolving task state. §20: *"The task state
evolves rather than producing disconnected search calls."*

It is also the document with the hardest integration problem, because **pluto has nowhere to put
per-task state today.**

---

## The plumbing problem

`Tool::execute(&self, raw_args: &str, ctx: &ExecutionContext)`
(`pluto-engine/src/tools/mod.rs:35`). Tools are zero-sized types behind `Arc<dyn Tool>`; there is no
`&mut self`. `ExecutionContext` (`tools/context.rs:71`) is `{ workspace_root, policy }` — fully
immutable, no interior mutability, every method taking `&self` and returning owned values. The only
mutable cross-call state anywhere in the tool layer is a process-global lock map at
`tools/fs/mod.rs:154`.

So the session must hang off `ExecutionContext`, which is the one object threaded to every
`execute` call:

```rust
pub struct ExecutionContext {
    pub workspace_root: PathBuf,
    policy: ExecutionPolicy,
    explore: Option<Arc<ExploreHandle>>,   // new; None disables every explore tool
}
```

Why this is the right seam:

- **No trait change.** `Tool` keeps its signature; the five existing tools are untouched.
- **Two construction sites** — `pluto-cli/src/runtime/bootstrap.rs:100` and
  `headless.rs:215` — plus the test helpers `with_test_policy`/`with_policy`. Add
  `with_explore(...)` as a builder method so both existing constructors keep working unchanged.
- **`Option` is the feature flag.** `None` means the explore tools return a clear "exploration engine
  not enabled" error, which is exactly the behavior wanted while this ships dark (08).
- **`AgentRunner` holds the context by value** (`agent.rs:466`) and passes `&this.execution_context`
  into tasks it spawns with `Arc::clone(self)`. The handle must therefore be internally shared and
  `Send + Sync`; an `Arc` field satisfies both.

### Lifecycle: where a task begins and ends

`run_loop` already knows. `agent.rs:670-677` handles a `Prompt` arriving in `Idle`/`Faulted` and
explicitly resets `tools_dispatched_this_turn` — that block *is* "a new task begins here". A task
ends at the `LlmCompleted` arm with no calls (`agent.rs:791-830`, which emits `PromptTurnComplete`), at
`PromptTurnCancelled` (`:840`), or at loop-exit cleanup (`:848-860`).

`ExploreHandle::begin_task(prompt)` is called from the first; `end_task()` from the others. All three
sites must be covered or sessions leak across tasks — asserted by a test that runs three prompts and
checks the session id changes each time.

**These are `run_loop` locals today, invisible to tools.** That is the actual change this document
makes to `pluto-engine`: a handle that both the loop and the tools can reach.

---

## Session state

```rust
pub struct TaskSession {
    pub id: SessionId,
    pub prompt: String,
    pub repo_state: RepoStateSnapshot,      // head + dirty set at task start
    pub scopes: Vec<ScopeCandidate>,
    pub entities: HashMap<EntityId, DiscoveredEntity>,
    pub edges: Vec<GraphEdge>,
    pub evidence: Vec<Evidence>,
    pub frontier: BinaryHeap<Candidate>,
    pub budget: ExplorationBudget,
    pub trace: Vec<TraceRecord>,
}
```

Held as `Arc<RwLock<TaskSession>>`: reads (search, inspect) far outnumber writes, and CROSS-CUTTING
§2 forbids holding a lock across an awaited I/O. The pattern throughout is *read a snapshot of what's
needed, drop the guard, do the work, take the write lock briefly to record results.*

### Working set feeds the scope ladder

The session's discovered entities are rung 1 of 05's ladder. This closes the loop that makes §15
work: a `search("idempotency")` issued after the agent has already looked at two files in
`pluto-engine/src/tools/` searches there first. Without the session, every search starts cold and
progressive widening has nothing to widen *from*.

### Frontier (§21)

```rust
priority = relevance × confidence ÷ exploration_cost
```

A `BinaryHeap` ordered by that. `exploration_cost` is estimated from file size and whether the
artifact is already cached — a cached neighbor is nearly free, an uncached 4000-line file is not.
This prevents graph explosion, which is the failure mode §21 exists to stop.

### Budgets (§22)

```rust
pub struct ExplorationBudget {
    max_searches: u32,        // 30
    max_files_parsed: u32,    // 300
    max_files_read: u32,      // 40
    max_graph_nodes: u32,     // 3000
    max_source_bytes: u64,    // ~50k tokens
    max_packages: u32,        // 20
}
```

Defaults from §22 and §28, all configurable under `[explore]`.

**Exhaustion is never a hard failure** (§22). It returns partial results with `budget_exhausted: true`
and a summary of what was skipped. §22's guidance is to *widen deliberately* rather than fail — so a
search that hits its budget mid-ladder reports the rung it reached, and the agent can request a wider
scope explicitly.

Budgets are per-task and reset in `begin_task`. A long conversation gets a fresh budget per user
prompt; that matches how the numbers were sized.

---

## Working memory map (§26)

The compact, agent-readable rendering of the session — §26 calls it *"the effective repomap: the map
of the repository relevant to this task."* Not the whole repo; §4 forbids that.

```
CURRENT EXPLORATION

Task: Investigate duplicate ledger writes during refunds.

Relevant packages: //payments/refunds, //ledger/client

Confirmed path:
  RefundEventConsumer.Handle → RefundProcessor.Process → LedgerClient.WriteRefund

Possible second path:
  RefundRetryWorker.Run → RefundProcessor.Process

Open questions:
  - Can both consumers process the same refund ID?
  - Is WriteRefund idempotent?

Evidence: refund_consumer.rs:41-69, refund_processor.rs:81-144
```

Rendered on demand, hard-capped in size, and **derived from the graph, never LLM-generated**. It is
returned as a section of explore-tool output rather than injected into the system prompt: the system
message is rebuilt every turn and sits at history index 0 (`agent.rs:923-928`, `1368-1381`), so
mutating it per turn would break the stable prefix that `max_history_bytes` windowing maintains for
provider prompt caching. That would cost real money on every turn to save tokens on some — a bad
trade, and a non-obvious one.

"Confirmed" vs "possible" comes from edge confidence (§25). "Open questions" are generated from
structural gaps — an unresolved low-confidence edge on a path the agent has traversed — not from
inference about intent.

---

## Traces (§35)

Every retrieval decision is recorded: query, intent, scopes tried, rungs climbed, results returned,
results the agent then acted on, files parsed, files read, budget consumed.

This is not debug logging. §35: *"This is essential for evaluating whether the engine is actually
better than grep + glob"* — it is the input to 09, and the only way to answer *why* a task went badly.

Written as JSONL to a separate `--trace` path (reserved in 01), **never** into the
`pluto.events/v1` stream — that schema is documented, versioned, and pinned by a test at
`headless.rs:454`. Same redaction standard as that test enforces: no file contents, no prompt bodies
beyond the task prompt itself, no credentials.

The "results the agent acted on" field requires correlating a later `inspect`/`read` back to the
search that surfaced the entity. The session already holds both, so this is a lookup, not inference.

---

## Files

**Added:** `pluto-explore/src/session/mod.rs` (`TaskSession`, `ExploreHandle`), `frontier.rs`,
`budget.rs`, `evidence.rs`, `working_map.rs`, `trace.rs`.

**Modified:** `pluto-engine/src/tools/context.rs` — add the `explore` field and
`with_explore` builder; keep `with_policy`/`with_test_policy` signatures unchanged.
`pluto-engine/src/agent.rs` — call `begin_task`/`end_task` at the four lifecycle sites above.
`pluto-engine/Cargo.toml` — depend on `pluto-explore`.

## Verification

1. **Lifecycle.** Drive `run_loop` with three sequential prompts (the `agent_fsm_test.rs`
   `run_loop_integration` pattern); assert three distinct session ids, budgets reset each time, and
   no state from task 1 visible in task 3.
2. **Cancellation and fault.** Cancel mid-turn and fault mid-turn; assert `end_task` runs on both
   paths and nothing leaks.
3. **Concurrent tools.** A turn issuing 8 explore calls at once — the real case since
   `spawn_tool_task` runs them concurrently. Assert no deadlock, a consistent final graph, and no
   lost writes. Run under `--test-threads` variation and, ideally, `loom` for the lock protocol.
4. **Lock discipline.** A test (or clippy lint) asserting no `.await` occurs while an
   `RwLockWriteGuard` is held.
5. **Frontier ordering.** Property test: expansion order is exactly descending priority; a cached
   candidate outranks an equal-relevance uncached one.
6. **Budget exhaustion.** Every budget dimension, driven to its limit individually; assert partial
   results, `budget_exhausted` set, an accurate skipped-scope summary, and **no `Err`**.
7. **Working map bounds.** Fabricate a 3000-node graph; assert the rendering stays under its cap and
   remains coherent (no dangling references to elided nodes).
8. **Trace completeness.** After a scripted task, assert every §35 field is populated and that a
   `search`→`inspect` correlation is recorded.
9. **Redaction.** Assert the trace file contains no file contents and no value of any env var named
   in `excluded_environment`.
10. **Disabled path.** `ExecutionContext` with `explore: None` — every explore tool returns a clear
    error, no panic, and the five existing tools behave identically to today.

## Out of scope

No agent-facing tool registration and no prompt guidance — that is 08. This document builds the state
container and wires its lifecycle; nothing the model sees changes yet.
