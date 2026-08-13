# Event-Driven Agent FSM — Refactor Plan

## Status

Shipped. Every acceptance criterion in §7 is satisfied by the current engine:
`AgentState`, `LlmPhase`, and `AgentInput` live in
`pluto-engine/src/agent/protocol.rs`, `run_loop` is a long-lived actor in
`pluto-engine/src/agent/runner.rs`, tools run concurrently, and the transition
table is covered by `pluto-engine/tests/agent_fsm_test.rs`.

Two things drifted after this plan landed, and the code — not this document —
is authoritative on both:

- `AgentState` gained a fifth variant, `AwaitingApproval`, for the tool-approval
  flow described in `docs/ARCHITECTURE_PERMISSIONS.md`. §3.1's four-variant
  claim is historical.
- The `MAX_ITERATIONS = 80` turn-depth guard described in §4 and §7 was replaced
  by the typed per-operation budget in
  `docs/plans/done/PROMPT_TURN_BUDGET_REDESIGN_PLAN.md`. `max_turns` no longer exists.

Retained for the §4 transition table, which the FSM tests still reference.

## 0. Context

This plan supersedes an earlier sketch (a 4-variant `AgentState` with
`FsmInput`/`UserMessage` naming, since deleted — see git history for
`docs/FSM_REFACTOR.md`). It refactors `pluto-engine/src/agent.rs` from a synchronous `step_agent` loop into an event-driven actor model with pure state transitions and concurrent background tasks.

> **Amendment (D8 revised):** the original D8 split `Thinking` into three
> unit variants (`Thinking`/`Streaming`/`Reasoning`). In review, the three
> states shared five of six transition arms — they were one state with a
> phase marker, not three states. They are now collapsed into
> `AwaitingLlm { phase: LlmPhase }` (`LlmPhase::Connecting | Streaming |
> Reasoning`). The CLI never consumed `AgentState` (it renders from
> `AgentEvent` via its own `Screen` model), confirming the split was a
> rendering concern that had leaked into the control-flow type. This
> document is updated throughout to match.

### Current state of `agent.rs` (problems addressed)

1. **Redundant terminal states** — `AwaitingUser` and `Finished` are semantically identical (both end the turn).
2. **Blocking tool execution** — `for call in &calls` at `agent.rs:136` serializes tools; no concurrency, no cancellation.
3. **Silent error swallowing** — `StreamEvent::Error` breaks the inner loop and falls through to `Finished`; `provider.stream()` `?` propagates up and leaves DB stuck in `Thinking`. No `Faulted` state.
4. **CLI bypasses the FSM** — `main.rs:158` writes `AgentState::Thinking` directly to the DB. The `AwaitingUser → Thinking` transition lives in the driver, not the engine.
5. **Cancellation is a task abort** — `app.rs:88` calls `handle.abort()` on the whole run_loop task. No cleanup, no DB reset.
6. **Circular import** — `store/mod.rs:9` does `use crate::agent::AgentState;`. Accepted (decision D1).
7. **`execute_call` returns `String`** — tool errors flatten to strings; FSM can't distinguish success from failure.
8. **Provider lookup `.expect()`s** — `agent.rs:69` panics on missing provider.
9. **`Agent` has all-`pub` fields, no `new()`** — built inline at `main.rs:103`.
10. **Zero agent-loop tests.**

## 1. Locked decisions

| ID | Decision |
|---|---|
| D1 | `AgentState` stays in `agent` module (circular import accepted) |
| D2 | Persist every transition to SQLite (crash-safe; load is trivial at this scale). Persist only when the state **variant** changes, not when accumulated data changes. Phase changes within `AwaitingLlm` (`Connecting → Streaming`, etc.) are data changes and do NOT persist — phase is cosmetic on recovery. |
| D3 | `ExecutingTools { pending: HashSet<ToolCallId> }` in state; `HashMap<ToolCallId, JoinHandle>` bookkeeping in `run_loop` |
| D4 | On cancel: **save** partial assistant text to history, then → Idle. The `spawn_llm_task` saves the partial text before sending `AgentInput::LlmCancelled`. |
| D5 | `Faulted` recoverable: `Faulted + Prompt → AwaitingLlm`. A late `LlmFailed` arriving in `Faulted` is dropped — the first error is the root cause and is kept. |
| D6 | `execute_call` → `Result<String, ToolError>` in this refactor |
| D7 | `AgentEvent` channel stays `mpsc` |
| D8 | **(amended)** The LLM-busy period is one state, `AwaitingLlm { phase: LlmPhase }`, with `LlmPhase = Connecting` (pre-first-token), `Streaming` (assistant tokens), `Reasoning` (reasoning tokens). `phase` is a marker only — no accumulated text. The text is never in `AgentState`; it lives in `spawn_llm_task`'s local accumulator and is saved to DB on completion. See §3.1. |
| D9 | `AgentInput` has two categories: external (`Prompt`, `CancelRequested`) sent by frontends via `Agent::prompt()` / `Agent::cancel()`; internal (`StreamingStarted`, `ReasoningStarted`, `LlmCompleted`, `LlmFailed`, `LlmCancelled`, `ToolCompleted`, `ToolFailed`) sent only by background tasks via private `input_tx`. Frontends never construct internal variants. `AgentInput::UserMessage` renamed to `Prompt` — the engine doesn't know about "users." |
| D10 | `TextChunk`/`ReasoningChunk` are `AgentEvent`s only (rendering channel), NOT `AgentInput`s (control flow). `spawn_llm_task` sends `AgentEvent::TextChunk` per token (for real-time rendering) but sends `AgentInput::StreamingStarted`/`ReasoningStarted` only on phase switches (first token, and each reason↔assistant switch). The engine never holds accumulated text in state. |
| DB | Wipe `agent_states` table on first run of new version |
| Naming | `FsmInput` → `AgentInput`; `UserMessage` → `Prompt`; `AgentEvent` unchanged; `AgentState` gains `AwaitingLlm { phase: LlmPhase }` (D8, amended) |
| Cancel mechanics | `CancellationToken` per LLM task + `LlmCancelled` variant (no payload — task saves partial text before sending) |
| Phase ordering | CLI rewrite is the **last** phase |
| CLI model | CLI is event-driven — receives `AgentEvent`s and renders directly. No `AgentPhase`, no parallel FSM. Frontends call `Agent::prompt()` / `Agent::cancel()` — they never see `AgentInput`. See `docs/plans/done/UI_REFACTOR_PLAN.md`. |

## 2. Target architecture

```
                              ┌────────────────────────────────────┐
                              │  pluto-cli (driver)                 │
                              │   Enter   ──► agent.prompt(text)    │
                              │   Escape  ──► agent.cancel()         │
                              └──────────────┬─────────────────────┘
                                             │ input_tx (mpsc<AgentInput>) — private
                                             ▼
┌──────────────────────────────────────────────────────────────────┐
│  Agent::run_loop  (long-lived actor task)                         │
│   loop {                                                          │
│     1. recv() AgentInput                                           │
│     2. next = transition(state, &input)        ◄── pure, no I/O  │
│     3. if discriminant(state) != discriminant(next):              │
│          history_store.update_state(next)       ◄── D2            │
│     4. match next {                                              │
│          AwaitingLlm    => spawn_llm_task(input_tx.clone(), …)    │
│          (phase change  => {} — LLM task already running;         │
│           same variant)                                           │
│          ExecutingTools => for call in calls {                    │
│                            h = spawn_tool_task(input_tx.clone()) │
│                            pending_handles.insert(call.id, h)     │
│                          }                                       │
│          Idle | Faulted => {}                                    │
│        }                                                         │
│     5. state = next                                              │
│   }                                                              │
└──────────────┬─────────────────────────────────┬────────────────┘
               │                                  │
               │ spawn_llm_task                   │ spawn_tool_task
               │  - CancellationToken             │  - tools.execute_call()
               │  - provider.stream()             │  - emit ToolStarted/ToolResult
               │  - emit AgentEvent::TextChunk/   │  - save tool message
               │    ReasoningChunk (to event_tx)  │  - send ToolCompleted/ToolFailed
               │  - send AgentInput::Streaming-   │    (to input_tx)
               │    Started/ReasoningStarted      │                                  │
               │    (on phase switches)           │                                  │
               │  - accumulate text locally       │                                  │
               │  - save assistant message        │                                  │
               │  - send LlmCompleted/LlmFailed/  │                                  │
               │    LlmCancelled (no payload)     │                                  │
               ▼                                  ▼
               ┌─────────────────────────────────────────┐
               │  AgentEvent channel (mpsc<AgentEvent>)  │
               │  → consumed by pluto-cli Screen model   │
               │  → event-driven rendering (no AgentPhase)│
               └─────────────────────────────────────────┘
```

### Key invariants

- **`transition()` is pure** — no I/O, no tokio. State holds `HashSet<ToolCallId>` of pending IDs; `run_loop` keeps a parallel `HashMap<ToolCallId, JoinHandle>`. `transition()` removes IDs from the set; `run_loop` removes handles from the map.
- **`AgentEvent`s are emitted from the background tasks directly** — `run_loop` is not a UI relay. `spawn_llm_task` sends `AgentEvent::TextChunk` per token (rendering) but `AgentInput::StreamingStarted`/`ReasoningStarted` only on phase switches (control flow). Tokens are not FSM inputs.
- **`AgentState` stays in `agent`** (D1) — the circular import with `store` is accepted.
- **`AgentEvent` (output) is unchanged** — the CLI's `Screen` consumes it
  directly (no `AgentPhase`).
- **`Faulted` is recoverable** (D5) — `Faulted + Prompt → AwaitingLlm`.
- **Persistence is variant-gated** (D2) — `run_loop` calls `update_state` only when `discriminant(state) != discriminant(next)`. Phase changes within `AwaitingLlm` share a discriminant and do not persist. Reduces DB writes to ≤ 3-4 per turn.
- **Text accumulation is in `spawn_llm_task`** (D10) — the task keeps a local `String`, pushes every chunk, and saves to `history_store` on completion/cancel. `AwaitingLlm.phase` is a marker; it carries no text. `run_loop` does not extract text from state.
- **Frontends use `Agent::prompt()` / `Agent::cancel()`** (D9) — they never see `AgentInput` or `input_tx`. Internal variants (`StreamingStarted`, `LlmCompleted`, etc.) are sent only by background tasks via the private channel.

## 3. Types

### 3.1 `AgentState`

```rust
/// The persistent state of the agent FSM.
///
/// The LLM-busy period is a single state, `AwaitingLlm`, with a `phase`
/// field marking what the stream is producing (D8, amended):
/// - `Connecting` — request sent, no tokens yet (spinner only)
/// - `Streaming` — assistant tokens arriving
/// - `Reasoning` — reasoning tokens arriving
///
/// The state carries **no accumulated text**. The text lives in
/// `spawn_llm_task`'s local `String` accumulator and is saved to the DB as
/// a message on completion/cancel (D10). `phase` exists for control flow
/// and logging only; phase changes are not persisted (D2 persists on
/// variant change) and are not recovery-critical.
///
/// Why not `AwaitingLlm { text: String }`? Because (a) the engine would
/// persist every token to `agent_states` (or need a discriminant check to
/// avoid it), (b) the text is already saved as messages — double storage,
/// (c) the engine doesn't need the text for control flow, and (d)
/// headless/CI consumers read messages from the DB, not from state. The
/// text is a rendering and persistence concern, not a control-flow concern.
///
/// Persistence (D2): `run_loop` persists only when the state **variant**
/// changes (via `std::mem::discriminant`). Phase changes within
/// `AwaitingLlm` share a discriminant and do not persist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentState {
    Idle,
    AwaitingLlm { phase: LlmPhase },
    ExecutingTools { pending: HashSet<ToolCallId> },
    Faulted(String),
}

/// Phase marker within `AgentState::AwaitingLlm` — what the in-flight LLM
/// stream is currently producing. This is **data, not a state**:
/// `StreamingStarted`/`ReasoningStarted` update this field on every
/// reason↔assistant switch; they do not move the FSM to a new variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LlmPhase {
    Connecting,
    Streaming,
    Reasoning,
}
```

### 3.2 `AgentInput` (renamed from `FsmInput`)

```rust
/// Inputs that drive the FSM forward.
///
/// Two categories (D9):
/// - **External** (`Prompt`, `CancelRequested`): sent by frontends via
///   `Agent::prompt()` / `Agent::cancel()`. Frontends never construct
///   internal variants.
/// - **Internal** (`StreamingStarted`, `ReasoningStarted`, `LlmCompleted`,
///   `LlmFailed`, `LlmCancelled`, `ToolCompleted`, `ToolFailed`): sent
///   only by background tasks (`spawn_llm_task`, `spawn_tool_task`) via
///   the private `input_tx` channel.
///
/// `TextChunk`/`ReasoningChunk` are NOT here — they're `AgentEvent`s
/// (rendering channel), not `AgentInput`s (control flow). `spawn_llm_task`
/// sends `AgentEvent::TextChunk` per token but `AgentInput::StreamingStarted`
/// only on phase switches (D10).
#[derive(Debug, Clone)]
pub enum AgentInput {
    // ── External (frontend → engine via Agent::prompt() / Agent::cancel()) ──
    /// A prompt from any source (CLI, CI, web, test). Renamed from
    /// `UserMessage` — the engine doesn't know about "users."
    Prompt(String),
    /// The user/frontend requested to cancel the current operation.
    CancelRequested,

    // ── Internal (background tasks → run_loop via private input_tx) ──
    /// Assistant tokens started arriving. Updates `AwaitingLlm.phase` to
    /// `Streaming`. Sent by `spawn_llm_task` on the first assistant token
    /// AND on every reason→assistant switch.
    StreamingStarted,
    /// Reasoning tokens started arriving. Updates `AwaitingLlm.phase` to
    /// `Reasoning`. Sent by `spawn_llm_task` on the first reasoning token
    /// AND on every assistant→reason switch.
    ReasoningStarted,
    /// LLM stream finished successfully. Carries any tool calls the model
    /// requested. Transitions `AwaitingLlm → ExecutingTools|Idle`.
    /// `spawn_llm_task` saves accumulated text before sending this.
    LlmCompleted { calls: Vec<ToolCall> },
    /// LLM stream aborted with an error.
    LlmFailed(String),
    /// LLM stream was cancelled via CancellationToken. No payload — the
    /// task saves accumulated partial text to history before sending this.
    LlmCancelled,
    /// A background tool task finished successfully.
    ToolCompleted { id: ToolCallId, result: String },
    /// A background tool task failed.
    ToolFailed { id: ToolCallId, error: String },
}
```

### 3.3 `ToolError` (new — D6)

```rust
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("unknown tool: {0}")]
    UnknownTool(String),
    #[error(transparent)]
    Execution(#[from] anyhow::Error),
}
```

### 3.4 `Agent` struct (private fields + `new()` + public API)

```rust
pub struct Agent<H: HistoryStore> {
    history_store: Arc<H>,
    llm_providers: LlmProviderRegistry,
    active_provider_id: String,
    tools: ToolRegistry,
    execution_context: ExecutionContext,
    event_tx: mpsc::Sender<AgentEvent>,
    input_tx: mpsc::Sender<AgentInput>,  // private — frontends use prompt()/cancel()
}

impl<H: HistoryStore> Agent<H> {
    pub fn new(/* ... */) -> Self;

    /// External: send a prompt from any source (CLI, CI, web, test).
    /// Sends `AgentInput::Prompt(text)` on the internal channel.
    pub async fn prompt(&self, text: String) -> Result<()>;

    /// External: request cancellation of the current operation.
    /// Sends `AgentInput::CancelRequested` on the internal channel.
    pub async fn cancel(&self) -> Result<()>;

    /// External: subscribe to the AgentEvent stream for rendering.
    /// Returns a new receiver (event_tx is a broadcast-like channel, or
    /// the original receiver is passed out once at construction).
    pub fn subscribe(&self) -> mpsc::Receiver<AgentEvent>;

    /// Internal: the actor loop. Spawned once at startup.
    pub async fn run_loop(self: Arc<Self>, session_id: &str, mut input_rx: mpsc::Receiver<AgentInput>) -> Result<()>;
}
```

Frontends call `prompt()` / `cancel()` / `subscribe()`. They never see `AgentInput` or `input_tx`.

## 4. Exhaustive transition table

Every `(state, event)` cell. Implemented via approach B (sub-match per state with `_ => state` fallbacks) so no-op cells collapse.

```
                        | Prompt           | CancelRequested   | StreamingStarted      | ReasoningStarted      | LlmCompleted{calls}                | LlmFailed(msg)   | LlmCancelled     | ToolCompleted{id,result}  | ToolFailed{id,error}      |
------------------------+------------------+-------------------+-----------------------+-----------------------+-------------------------------------+-------------------+-------------------+---------------------------+---------------------------+
Idle                    | AwaitingLlm      | (drop)            | (drop, log)           | (drop, log)           | (drop, log)                         | (drop, log)       | (drop, log)       | (drop, log)               | (drop, log)               |
                        | (Connecting)     |                   |                       |                       |                                     |                   |                   |                           |                           |
AwaitingLlm{phase}      | (drop, log)      | (no-op, cancels)  | phase := Streaming    | phase := Reasoning    | if calls.empty() { Idle }           | Faulted(msg)      | Idle              | (drop — orphan)          | (drop)                    |
                        |                  |                   | (same variant)        | (same variant)        | else { ExecutingTools{pending:ids} }|                   |                   |                           |                           |
ExecutingTools{p}       | (drop, log)      | abort all → Idle  | (drop, log)           | (drop, log)           | (drop, log)                         | (drop, log)       | (drop, log)       | if p.remove(id)...        | if p.remove(id)...        |
                        |                  |                   |                       |                       |                                     |                   |                   |   empty? AwaitingLlm      |   empty? AwaitingLlm      |
                        |                  |                   |                       |                       |                                     |                   |                   |   (Connecting) : same     |   (Connecting) : same     |
Faulted(msg)            | AwaitingLlm      | (drop)            | (drop, log)           | (drop, log)           | (drop, log)                         | (drop — keep      | (drop, log)       | (drop, log)               | (drop, log)               |
                        | (Connecting)     |                   |                       |                       |                                     |  first error)     |                   |                           |                           |
```

### Notes on specific cells

- **`AwaitingLlm + StreamingStarted → phase := Streaming`** — assistant tokens are arriving. `spawn_llm_task` emits `AgentEvent::TextChunk(s)` to `event_tx` per token (CLI renders immediately) and sends `AgentInput::StreamingStarted` to `input_tx` on the first token and each reason→assistant switch. This is a *same-variant* update (D2: not persisted). The engine never holds the accumulated text in state (D10).
- **`AwaitingLlm + ReasoningStarted → phase := Reasoning`** — same pattern for reasoning tokens, including the assistant→reason interleave some models produce (previously a silent drop under the three-variant design).
- **`AwaitingLlm + LlmCompleted`** — the LLM stream ended. `spawn_llm_task` saves accumulated text to history before sending this. If there are tool calls → `ExecutingTools`; if no tool calls → `Idle`.
- **`AwaitingLlm + LlmCancelled`** — cancel fires. `spawn_llm_task` saves accumulated partial text to history (D4) before sending `LlmCancelled` (no payload). `transition()` → `Idle`.
- **`AwaitingLlm + LlmFailed`** — stream errored. `spawn_llm_task` may have partial text; it saves it before sending `LlmFailed(msg)`. `transition()` → `Faulted(msg)`.
- **`AwaitingLlm + ToolCompleted` (drop)** — with concurrent execution, a tool may finish before `LlmCompleted` arrives. `transition()` is pure and can't peek at in-flight tasks, so the orphan event is dropped. `run_loop` discards it.
- **`AwaitingLlm + CancelRequested` (no-op)** — `run_loop` fires the LLM task's `CancellationToken` *before* invoking `transition(CancelRequested)`. The LLM task observes the token, saves partial text, and sends `LlmCancelled` (no payload). `transition(LlmCancelled)` → `Idle`. So `transition(CancelRequested)` is a no-op because the real work happens via `LlmCancelled`.
- **`ExecutingTools + CancelRequested`** — `run_loop` aborts all `JoinHandle`s in `pending_handles`, clears the set, returns `Idle`. Tool messages already persisted remain in history.
- **`ExecutingTools + ToolCompleted/Failed`** — `transition` removes the ID from `pending: HashSet`. `run_loop` removes the corresponding handle from `pending_handles: HashMap`. If `pending` becomes empty, transition to `AwaitingLlm { phase: Connecting }` (spawns next LLM turn).
- **Unknown `ToolCompleted` ID** (not in `pending`) — drop + log. Self-verifying membership prevents silent drift.
- **`Faulted + LlmFailed` (drop)** — a late failure from an already-dead task must not overwrite the original error; the first error is the root cause (D5).
- **`(drop, log)`** — `transition()` returns the unchanged state; `run_loop` logs the unexpected event at `warn` level. No panic.

## 5. Phased implementation

All phases ship as **scaffolding only** (`todo!()` bodies) per AGENTS.md, until you unlock full implementation.

### Phase 0 — DB migration

- On startup, `DROP TABLE IF EXISTS agent_states; CREATE TABLE agent_states (...)`.
- Wipe-only (per DB decision). Existing rows serialize the old enum (`AwaitingUser`/`Finished`); no attempt at in-place migration.
- File: `pluto-engine/src/store/sqlite.rs`

### Phase 1 — New types + `transition()` skeleton

- Define `AgentState` with new variants (stays in `agent` module per D1).
- Define `AgentInput` (renamed from `FsmInput`).
- Add `Agent::new(...)` constructor; make all fields private.
- Add `input_tx: mpsc::Sender<AgentInput>` field to `Agent`.
- Skeleton `transition(&self, state: AgentState, input: &AgentInput) -> AgentState` with the full `match (state, &input)` table, each arm `todo!()`.
- Skeleton `run_loop(&self, session_id: &str, mut input_rx: mpsc::Receiver<AgentInput>) -> Result<()>` with `todo!()`.
- File: `pluto-engine/src/agent.rs`
- Ripples: `pluto-cli/src/main.rs:103-110` (construct via `Agent::new(...)` instead of struct literal).

### Phase 2 — Tool error channel (D6)

- `ToolError` enum: `UnknownTool(String) | Execution(anyhow::Error)`.
- `ToolRegistry::execute_call(&self, call: &ToolCall, ctx: &ExecutionContext) -> Result<String, ToolError>`.
- All `Tool::execute` impls already return `Result<String, anyhow::Error>` — wrapping is at the registry level (propagate via `?` and `.map_err(ToolError::Execution)`).
- File: `pluto-engine/src/tools/mod.rs`
- No changes to individual tool impls.

### Phase 3 — Side-effect task wrappers

- `spawn_llm_task(session_id, agent, input_tx, cancel_token) -> JoinHandle<Result<()>>`:
  - Selects on `cancel_token.cancelled()` alongside the stream's `next()`.
  - Keeps a local `String` accumulator for assistant text and a separate one for reasoning text, plus a local `LlmPhase` to detect phase switches.
  - On first `StreamEvent::TextChunk(s)`: emit `AgentEvent::TextChunk(s)` to `event_tx` (CLI renders), AND send `AgentInput::StreamingStarted` to `input_tx` (phase update to `Streaming`).
  - On subsequent `TextChunk(s)`: emit `AgentEvent::TextChunk(s)` to `event_tx` only (NO `AgentInput` — not a control-flow event). Push `s` to local accumulator.
  - On first `StreamEvent::ReasoningChunk(s)`: emit `AgentEvent::ReasoningChunk(s)`, AND send `AgentInput::ReasoningStarted` (phase update to `Reasoning`).
  - On subsequent `ReasoningChunk(s)`: emit `AgentEvent::ReasoningChunk(s)` only. Push to reasoning accumulator.
  - On reason→assistant switch: save accumulated reasoning text to history, send `AgentInput::StreamingStarted` (phase update to `Streaming`).
  - On assistant→reason switch (models may interleave): send `AgentInput::ReasoningStarted` (phase update to `Reasoning`).
  - On cancel: stop reading, save accumulated partial text as assistant message (D4), send `AgentInput::LlmCancelled` (no payload).
  - On normal completion: save accumulated text to history as assistant message, send `AgentInput::LlmCompleted { calls }`.
  - On stream error: save any accumulated partial text, send `AgentInput::LlmFailed(msg)`.
  - Emits `AgentEvent::StreamUsage` directly to `event_tx`.
  - **Key**: the accumulated text lives in the task's local `String`, NOT in `AgentState`. The engine state is just a phase marker. This keeps `transition()` pure (no string mutation) and avoids per-token DB writes.
- `spawn_tool_task(session_id, agent, call, input_tx) -> JoinHandle<Result<()>>`:
  - Emits `AgentEvent::ToolStarted`.
  - Calls `tools.execute_call(...)` (now returns `Result`).
  - On `Ok`: emit `AgentEvent::ToolResult`, save tool message, send `AgentInput::ToolCompleted { id, result }`.
  - On `Err`: emit `AgentEvent::ToolResult` with error string (UI doesn't need a separate error variant), save tool message with error content, send `AgentInput::ToolFailed { id, error }`.
- Both tasks hold `Arc<Agent<H>>` and a clone of `input_tx`.
- Files: `pluto-engine/src/agent.rs` (or new `pluto-engine/src/agent/tasks.rs` if the file gets large).

### Phase 4 — `run_loop` implementation

- Long-lived `select!` / loop over `input_rx.recv()`.
- Maintains `HashMap<ToolCallId, JoinHandle<Result<()>>>` for live tool tasks, mirroring `ExecutingTools.pending`.
- Maintains `Option<CancellationToken>` for the live LLM task.
- On `AgentInput`:
  1. `next = transition(state, &input)`
  2. **Persistence gate (D2)**: if `discriminant(&state) != discriminant(&next)`, persist `next` to `agent_states`.
  3. Side-effect dispatch per `next`:
     - `AwaitingLlm` (entered from `Idle`/`Faulted`/`ExecutingTools`) → create `CancellationToken`, `spawn_llm_task(...)`, store token + handle.
     - `AwaitingLlm` phase change (same variant) → no spawn (LLM task is already running; phase is just a marker).
     - `ExecutingTools { pending }` → for each call ID, `spawn_tool_task(...)`, insert handle into `pending_handles`.
     - `Idle` / `Faulted` → no spawn; clear any live handles/tokens.
   4. `state = next`
- **No side-effect text extraction** — `spawn_llm_task` owns the text accumulator and saves to history itself. `run_loop` doesn't extract text from state (there is none — `phase` is a marker).
- **Tool filtering** (pre-transition side-effect):
  - On `LlmCompleted { calls }`: `run_loop` filters `calls` through `self.spec.allowed_tools().is_allowed(name)` **before** calling `transition()`.
  - If all calls are allowed: pass `LlmCompleted { calls }` to `transition()` → `ExecutingTools`.
  - If any call is disallowed: emit `AgentEvent::Error`, replace the input with `AgentInput::LlmFailed("agent '{name}' cannot use tool '{tool}'")`, `transition() → Faulted`. The agent never enters `ExecutingTools` with disallowed tools.
  - `spawn_tool_task` does NOT check permissions — `run_loop` guarantees only allowed calls reach it.
- **Cancel handling**:
  - `CancelRequested` in `AwaitingLlm`: fire `CancellationToken`. The LLM task saves accumulated text, sends `LlmCancelled` (no payload), which arrives next iteration and transitions to `Idle`.
  - `CancelRequested` in `ExecutingTools`: abort all `pending_handles`, clear the map, `transition(ExecutingTools, CancelRequested) → Idle`, persist.
- **Turn-depth limit** (preserves `MAX_ITERATIONS = 80`):
  - Counter in `run_loop` (not in state). Increments on each entry into `AwaitingLlm` (each LLM turn).
  - On overflow: emit `AgentEvent::Error("max turns")`, `transition → Faulted("max turns")`, persist, stop.
- **Open item (crash recovery)**: a bootstrapped `AwaitingLlm`/`ExecutingTools` state has no live task behind it — the session wedges waiting for events that never arrive. Masked today by the startup table-wipe (DB decision). Needs a reconcile-on-boot decision (e.g. coerce active persisted states to `Faulted`/`Idle`) before the wipe is ever relaxed.
- File: `pluto-engine/src/agent.rs`

### Phase 5 — Provider lookup hardening

- `LlmProviderRegistry::get` → return `Result<&dyn LlmProvider, _>` (no panic).
- `spawn_llm_task` calls it; on miss, sends `AgentInput::LlmFailed("unknown provider: ...")`.
- `transition(AwaitingLlm, LlmFailed) → Faulted`.
- File: `pluto-engine/src/providers/registry.rs`, `pluto-engine/src/agent.rs`

### Phase 6 — Tests

- `MockProvider` implementing `LlmProvider` — returns canned `StreamEvent` sequences from a scripted queue.
- `MockTool` implementing `Tool` — configurable success/failure/delay (via `tokio::time::sleep`).
- Unit test `transition()` for every cell of the table — pure, no async, no I/O. Asserts state transitions and that dropped events don't mutate state.
- Integration test: drive `run_loop` via `agent.prompt()` / `agent.cancel()`, assert state sequence + emitted `AgentEvent`s against a mock provider/tool pair.
- Edge cases to cover:
  - `AwaitingLlm + StreamingStarted → phase := Streaming` (first token, and from any phase).
  - `AwaitingLlm + ReasoningStarted → phase := Reasoning` (first reasoning token, and the assistant→reason interleave).
  - Cancel during `AwaitingLlm` (task saves partial text, sends `LlmCancelled` with no payload).
  - Cancel during `ExecutingTools` (handles aborted, → Idle).
  - Unknown `ToolCompleted` ID dropped (state unchanged).
  - `Faulted` recovery via `Prompt`; late `LlmFailed` in `Faulted` dropped (first error kept).
  - Max-iterations overflow → `Faulted`.
  - Concurrent tool completion (two `ToolCompleted` in a row).
  - Persistence discriminant check: phase changes within `AwaitingLlm` are same-variant → NOT persisted; variant changes persist.
- File: `pluto-engine/tests/agent_fsm_test.rs` (new)

### Phase 7 — CLI integration rewrite

**This phase is now driven by `docs/plans/done/UI_REFACTOR_PLAN.md`** — the CLI is event-driven, with no `AgentPhase` and no parallel FSM. This section summarizes the engine-side changes only.

- `run_loop` is spawned **once at startup** as a long-lived task (not per-turn).
- Channel wiring:
  - `input_tx: mpsc::Sender<AgentInput>` is private to `AgentRunner`. Frontends call `runner.prompt(text)` / `runner.cancel()` — they never see `input_tx` or `AgentInput`.
  - `event_rx` feeds `Screen::on_event` directly (no `App::handle_event`).
- On `Enter`:
  1. `screen.submit_input()` → get input string and cement the echo.
  2. `db.save_message(session_id, Message { role: User, content: input, .. })`.
  3. `runner.prompt(input).await` — sends `AgentInput::Prompt(text)` internally.
  4. `Screen::submit_input()` starts the thinking spinner immediately.
  5. **No `db.update_state(AwaitingLlm)`** — that's now `run_loop`'s job.
- On interactive TUI `Escape` (headless mode still uses `Ctrl-C`):
  1. `runner.cancel().await` — sends `AgentInput::CancelRequested` internally.
  2. **No `handle.abort()`** — `run_loop` handles cancellation via `CancellationToken`. Abort is only a forced fallback if `run_loop` itself wedges (remove after verification).
- **No `AgentPhase`** — the CLI renders directly from `AgentEvent`s via the
  `Screen -> Frame -> TermOp -> TermSink` pipeline. See
  `docs/plans/done/UI_REFACTOR_PLAN.md` for the full CLI design.
- **No `AgentInput` import in CLI** — the CLI calls `runner.prompt()` / `runner.cancel()`. It never constructs or sends `AgentInput` variants.
- Files: `pluto-cli/src/main.rs`, `pluto-cli/src/app.rs`, `pluto-cli/src/ui/`

## 6. Risks / open items to watch during implementation

- **`transition()` purity vs `HashSet`/`JoinHandle` split** — state holds IDs, `run_loop` holds handles. They must stay in sync; a bug here means orphaned handles or stuck states. Tests must cover the join.
- **Text accumulation is in `spawn_llm_task` local `String`** — if the task panics mid-stream, partial text is lost. Mitigation: save on each chunk? No — accept the loss; the cancel path saves before exiting, and panics are bugs to fix, not expected control flow.
- **Phase-switch tracking** — `spawn_llm_task` must track its local `LlmPhase` so it sends `StreamingStarted`/`ReasoningStarted` only on actual switches, not per chunk. A bug here (sending per chunk) would cause redundant same-variant updates — harmless (idempotent phase set) but noisy. Tests should cover the "phase switches only" invariant.
- **`AgentInput` channel backpressure** — `mpsc` capacity (currently 1024 for `AgentEvent`). Pick a sensible bound for `input_tx`. Concurrent tool completions could burst; 1024 is plenty. Phase-start inputs are sent only on switches, so no flooding from tokens.
- **`tokio::task::JoinError` on abort** — when aborting tool handles during `CancelRequested`, the `JoinHandle::abort()` returns `JoinError::Cancelled` on await. `run_loop` should drop the handle without awaiting (we don't care about the result on cancel).
- **Partial-text save on cancel** — the LLM task saves the partial as a `Role::Assistant` message. If the partial is empty, skip the save (avoid empty assistant messages in history).
- **`SqliteStore` write contention** — D2 means N writes per turn (one per variant change). Phase changes within `AwaitingLlm` are same-variant → not persisted → ≤ 3-4 writes per turn. SQLite single-writer lock serializes them; at this scale it's fine.
- **`serde` compatibility of `AgentState`** — `HashSet<ToolCallId>` serializes fine as a JSON array. `AwaitingLlm { phase }` is a struct variant — `{"AwaitingLlm": {"phase": "Streaming"}}`. `Faulted(String)` is a tuple variant — `{"Faulted": "msg"}`. Confirm the existing `SqliteStore::update_state` JSON encoding round-trips this.
- **CLI's `agent_task` semantics change** — currently it's a per-turn AbortHandle for the whole run_loop. After refactor, it's a long-lived task. `cancel_or_quit` must be updated to call `agent.cancel()` instead of aborting by default; abort becomes the forced fallback.
- **`Agent::prompt()` / `Agent::cancel()` are async** — they send on `input_tx` and may block if the channel is full. At 1024 capacity this is unlikely, but frontends should be aware. If it becomes an issue, use `try_send` with backpressure handling.

## 7. Acceptance criteria

- `transition()` is pure (no `async`, no I/O, no `tokio`) and unit-tested for every `(state, event)` cell.
- `AgentState` has 4 variants: `Idle`, `AwaitingLlm { phase: LlmPhase }`, `ExecutingTools { pending }`, `Faulted(String)`; `LlmPhase` has 3 variants (`Connecting`, `Streaming`, `Reasoning`).
- `AgentInput` has 9 variants: `Prompt`, `CancelRequested` (external); `StreamingStarted`, `ReasoningStarted`, `LlmCompleted`, `LlmFailed`, `LlmCancelled` (no payload), `ToolCompleted`, `ToolFailed` (internal).
- `TextChunk`/`ReasoningChunk` are `AgentEvent`s only — NOT `AgentInput`s. `spawn_llm_task` sends `StreamingStarted`/`ReasoningStarted` on phase switches, not per chunk.
- `AgentState` carries NO text — text is in `spawn_llm_task`'s local accumulator, saved to DB on completion/cancel.
- `run_loop` persists state transitions only when the variant changes (D2 discriminant check); phase changes within `AwaitingLlm` are not persisted.
- `spawn_llm_task` accumulates text locally and saves to `history_store` on `LlmCompleted`/`LlmCancelled`/`LlmFailed`.
- `Agent` exposes `prompt()` / `cancel()` / `subscribe()` — frontends never see `AgentInput` or `input_tx`.
- `run_loop` is a long-lived actor that reacts only to `AgentInput` on its private channel.
- Tools run concurrently via `tokio::spawn`.
- `Escape` during `AwaitingLlm` saves partial assistant text (in the task) and returns to `Idle`.
- `Escape` during `ExecutingTools` aborts all tool tasks and returns to `Idle`.
- `Faulted` is recoverable: a `Prompt` after `Faulted` returns to `AwaitingLlm`; a late `LlmFailed` in `Faulted` keeps the original error.
- No `.expect()` / `panic!()` on provider lookup.
- `Agent` fields are private; constructed via `new()`.
- `execute_call` returns `Result<String, ToolError>`.
- CLI no longer writes `AgentState` to the DB directly.
- CLI has no `AgentPhase` — renders directly from `AgentEvent`s via the
  `Screen -> Frame -> TermOp -> TermSink` pipeline.
- CLI never imports or constructs `AgentInput` — calls `agent.prompt()` / `agent.cancel()`.
- `agent_states` table is wiped on first run of the new version.
- `MAX_ITERATIONS = 80` preserved as a turn-depth guard in `run_loop`.
- Unit + integration tests pass under `cargo test`.
