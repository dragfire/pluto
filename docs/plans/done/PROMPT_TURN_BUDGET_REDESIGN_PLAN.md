# Prompt Turn Budget Redesign

## Status

Implemented on branch `operation-budget`. Every gate below is green.

The FSM-refactor prerequisite was cleared first: that plan was verified shipped
against the current engine, given a `## Status` block recording the two points
where the code has since drifted from it, and moved to
`docs/plans/done/FSM_REFACTOR_PLAN.md`.

A review pass after the first implementation found four defects, all fixed:

- **Active-time cleanup discarded queued control inputs.** The drain treated
  every queued `AgentInput` as belonging to the dead prompt turn, but the channel
  also carries `ShutdownRequested` and `AgentSwitchRequested`. A shutdown
  swallowed there left the actor alive with no sender able to stop it.
  `drain_prompt_turn_inputs` now keeps control inputs in a `deferred` queue the
  loop drains first, and the cancellation path — which had the same hazard —
  goes through it too.
- **The deadline was not a hard boundary.** `next_wake` is biased towards
  inputs, so a ready tool completion beat an expired timer and could spawn the
  next provider request; a busy queue postponed enforcement indefinitely. An
  input that arrives after the deadline now only wins if `preempts_budget` says
  it must (cancel, shutdown, agent switch).
- **A large `max_active_secs` expired immediately.** `active_deadline` clamped
  `Instant::checked_add` overflow to *now*, turning the largest expressible
  budget into instant exhaustion — the opposite of the adjacent comment. It
  returns `None` (no reachable deadline) instead.
- **The v2 schema had no conformance test.** `every_emitted_event_kind_conforms_to_the_v2_schema`
  now writes one record of every kind and terminal status through the production
  `Recorder`, with payloads built from the engine's own types, and validates
  them against the published file.

Two deviations from the plan as written, both deliberate:

- **The active-time tests use the real clock with a one-second budget, not a
  paused one.** A paused Tokio clock auto-advances whenever the runtime is idle,
  and these tests are idle across sqlx pool acquires — both at setup and during
  the history writes that budget termination itself performs. The clock jumps
  past the pool's acquire timeout and the store fails, so the test measures the
  connection pool rather than the budget. The token and model-request tests need no
  clock at all. See `prompt_turn_budget` in `pluto-engine/tests/agent_fsm_test.rs`.
  The tracker's own deadline arithmetic is covered deterministically by unit
  tests in `agent::budget`, which need no runtime clock.

A later liveness fix added `max_model_silence_secs` to the current budget
configuration. It is not a fourth exhaustion outcome: it faults a provider
request that has not started, or has stopped, producing events. The three-limit
diagram below remains the historical scope of this completed redesign; see
`docs/AGENTS_AUTHORING.md` for the current configuration contract.
## Summary

Replace the ambiguous `max_turns` fuse with a typed, per-prompt-turn budget. The
Rust API is intentionally renamed. Configuration and the headless flag accept
the old `max_round_trips` spelling as a compatibility alias, while documentation
and new callers use `max_model_requests`.

Version 1 enforces three objective limits:

```text
accepted prompt
      |
      v
PromptTurnBudgetTracker
      |
      +-- LLM model requests: 800
      +-- active wall time: 4 hours
      +-- reported tokens: optional
      |
      v
complete normally OR persist partial work and return to Idle
```

Budget exhaustion is a controlled terminal outcome, not an agent fault. The
engine persists coherent history, emits a typed event, and waits for a new
prompt. Continuing requires explicit user input and starts a fresh prompt turn
budget.

Repeated-tool-call detection is explicitly out of scope. It is a loop breaker,
not a resource budget, and the hard model-request and active-time limits already
bound it. Add it separately only with a concrete reproduction and tests that
show why the resource limits are insufficient.

## Public Interfaces and Configuration

### Engine types

Add public `PromptTurnBudget`, deriving `Debug`, `Clone`, `Copy`, `PartialEq`,
`Eq`, `Serialize`, and `Deserialize`:

```rust
pub struct PromptTurnBudget {
    pub max_model_requests: NonZeroUsize,
    pub max_active_secs: NonZeroU64,
    pub max_total_tokens: Option<NonZeroU64>,
}
```

Defaults are 800 model requests, 14,400 active seconds, and no token cap. Token
limits are opt-in because provider usage reporting is not guaranteed.

Replace `Agent::max_turns()` with:

```rust
fn prompt_turn_budget(&self) -> PromptTurnBudget;
```

Replace `AgentSpec.max_turns` with `AgentSpec.budget`. Built-in build and plan
agents use `PromptTurnBudget::default()`.

Use a normal TOML table in `[[agents]]` entries and Markdown frontmatter:

```toml
[[agents]]
name = "reviewer"
provider = "openrouter"
tools = ["read_file", "search_files"]

[agents.budget]
max_model_requests = 800
max_active_secs = 14400
max_total_tokens = 1000000
```

For Markdown frontmatter, the same `[budget]` table appears inside the `+++`
block because one file contains one agent:

```toml
+++
name = "reviewer"

[budget]
max_model_requests = 800
max_active_secs = 14400
+++
```

Each budget field has its own default, so partial overrides remain valid. The
`NonZero*` fields reject zero during deserialization.

The legacy headless `[runtime]` path uses the same nested type:

```toml
[runtime]
model = "provider/model"

[runtime.budget]
max_model_requests = 800
max_active_secs = 14400
```

Do not add `deny_unknown_fields` to broad runtime or agent structs. Markdown
frontmatter already denies unknown fields and therefore rejects `max_turns`.
For ordinary engine TOML, add a narrow removed-key check at the configuration
loading boundary: parse the TOML syntax tree first, detect `max_turns` only in
the former supported locations (`[runtime]` and each `[[agents]]` item), and
return a path-qualified error naming the replacement `budget.max_model_requests`.
Continue tolerating unrelated unknown keys exactly as today.

### Headless and Harbor inputs

Replace headless arguments with:

```text
--max-model-requests
--max-active-secs
--max-total-tokens
```

Remove `--max-turns`; the existing unknown-argument path rejects it. Split
`HeadlessOptions::with_limits` into
`with_prompt_turn_budget(PromptTurnBudget)` and a tool-resource limits method so
prompt turn policy is not mixed with command timeout and output limits.

Update Harbor's constructor and command assembly to expose the three new fields
and remove `max_turns`. Omit `--max-total-tokens` when it is unset.

### Agent events

Add public event DTOs:

```rust
enum BudgetKind {
    ModelRequests,
    ActiveTime,
    TotalTokens,
}

struct BudgetUsage {
    model_requests: usize,
    active_millis: u64,
    tool_calls: usize,
    reported_input_tokens: u64,
    reported_output_tokens: u64,
}

enum BudgetWarning {
    TokenUsageUnavailable,
}

AgentEvent::BudgetExhausted {
    kind: BudgetKind,
    limit: u64,
    usage: BudgetUsage,
}

AgentEvent::BudgetWarning(BudgetWarning)
```

Extend internal `LlmCompleted` with `usage: Option<TokenUsage>`. The streaming
task continues emitting `StreamUsage` for presentation while returning the same
usage to the runner for enforcement.

## Engine Implementation

### 1. Clean cut and tracker extraction

- Remove every production and test use of `max_turns`, including the dead zero
  check in `runner.rs`, the test fixture in `catalog.rs`, runtime/headless
  option fields, the CLI config preservation fixture, Harbor arguments, and
  documentation.
- Introduce a private `PromptTurnBudgetTracker`; keep it outside `AgentState`
  because its counters are prompt-turn-local and not restart-resumable.
- Construct it when a prompt is accepted from `Idle` or `Faulted`.
- Snapshot the initiating agent's budget for the entire prompt turn. Agent changes
  remain queued until the prompt turn reaches a terminal boundary.
- Destroy it on completion, cancellation, fault, shutdown, or budget exhaustion.
  A later accepted prompt always receives a fresh tracker.
- Use saturating `u64` arithmetic for token and elapsed-time accounting.

Round-trip semantics remain exact: one round trip is one provider request,
regardless of streamed chunks or number of tool calls returned. Check the limit
immediately before spawning a request. Permit exactly `max_model_requests`
requests; if another request would be required, stop before sending it.

### 2. Active-time scheduler refactor

Treat the timer integration as the highest-risk implementation phase, not an
incidental runner edit. Isolate it in a reviewable change after the tracker and
model-request behavior are green.

- Count wall time only while the FSM is in `AwaitingLlm` or `ExecutingTools`.
  Exclude `Idle`, `Faulted`, and `AwaitingApproval` so user latency consumes no
  budget.
- Represent the tracker timer as accumulated active duration plus the instant
  at which the current active interval began. Use Tokio time so tests can pause
  and advance deterministically.
- Replace the bare `input_rx.recv().await` actor wait with a helper that selects
  between the next input and the current active deadline. Keep transition,
  persistence, and side-effect dispatch in `run_loop`; the helper only reports
  `Input`, `Deadline`, or `ChannelClosed`.
- Do not keep a pinned sleep across state changes. Recompute the remaining
  duration whenever the loop moves between active and excluded states. This
  makes approval pause/resume explicit and prevents a stale timer from firing.
- On a deadline during `AwaitingLlm`, cancel and join the LLM task so its partial
  assistant text is saved before termination.
- On a deadline during `ExecutingTools`, abort and join all active tools, record
  cancelled results for unresolved calls, and ensure descendant-process cleanup
  matches user cancellation.
- Drain or classify internal completion events produced by cancellation so they
  cannot emit a second terminal event or restart the FSM.
- Finish through the single budget-exhaustion path exactly once.

Existing provider and command timeouts remain request-specific controls. The
active-time deadline is the prompt-turn-wide preemption mechanism.

### 3. Token accounting

- Sum reported input and output tokens across provider requests in the current
  prompt turn.
- Enforce `max_total_tokens` only when configured.
- If a response reaches or exceeds the cap and requests tools, do not dispatch
  them. Persist cancelled tool results for every returned call so the assistant
  tool-call message remains provider-valid.
- If the response is already a normal final answer, complete successfully
  because no additional request or tool work will occur.
- If any response omits usage while a token cap is configured, emit one
  `BudgetWarning::TokenUsageUnavailable` per prompt turn and continue enforcing
  model-request and active-time limits. Do not claim that the token cap was
  enforced and do not fail solely because usage is unavailable.

### 4. Controlled termination and persistence

- Centralize termination in one runner method shared by pre-request,
  post-response, and deadline exhaustion.
- Extend `InterruptionCause` with typed budget exhaustion carrying `BudgetKind`.
  Map each kind to a stable database string. The existing text column can store
  these values, so no schema migration is required.
- Atomically close unresolved assistant tool calls with cancelled results,
  append a system history entry explaining why work stopped, and persist
  `AgentState::Idle`.
- Emit cancelled `ToolResult` events before `BudgetExhausted`, then emit
  `BudgetExhausted` exactly once.
- Apply a queued agent switch after reaching `Idle`, using the existing terminal
  boundary behavior.
- A new user prompt continues from durable history with a fresh budget. Do not
  add automatic continuation, a budget-extension state, or `/continue`.

## Frontend and Event Schema

### TUI

`BudgetExhausted` must flush completed tool batches, cement partial assistant
content, clear running tools and approvals, return the composer to editable
`Idle`, and render a non-error notice containing the exhausted dimension,
configured limit, usage snapshot, and instruction to send a follow-up.

`BudgetWarning` is nonterminal. Render it as a notice without clearing busy
state, running tools, or approval state.

### Headless schema v2

`docs/pluto.events.v1.schema.json` closes `kind` to a fixed enum, so adding event
kinds is not compatible. Introduce `docs/pluto.events.v2.schema.json`, change
the emitted discriminator to `pluto.events/v2`, and update the CLI, Harbor
adapter, mock gate, fixtures, and schema-validation tests atomically. Keep the
v1 schema file unchanged as the historical contract; the binary emits v2 only.

Version 2 adds `budget_exhausted` and `warning` to the closed `kind` enum,
defines their required payload fields, and adds `budget_exhausted` to the
closed set of allowed `terminal.status` values in its conditional schema. The
v2 wire spelling remains `round_trips` for backward compatibility even though
the Rust API calls the dimension `ModelRequests`.
Headless output for exhaustion is:

```json
{
  "kind": "budget_exhausted",
  "budget": "round_trips",
  "limit": 800,
  "usage": {
    "round_trips": 800,
    "active_millis": 1234,
    "tool_calls": 42,
    "reported_input_tokens": 1000,
    "reported_output_tokens": 200
  }
}
```

followed by:

```json
{"kind":"terminal","status":"budget_exhausted"}
```

Budget exhaustion exits with code `3`. Preserve `0` for completion, `2` for
faults, and `130` for cancellation. Record unavailable token usage as a
nonterminal `warning` event.

## Tests and Acceptance Gates

### Configuration and tracker

- Test default and partial `PromptTurnBudget` parsing, optional token omission,
  and rejection of every zero value.
- Test that `max_turns` is rejected in `[runtime]`, `[[agents]]`, Markdown
  frontmatter, CLI arguments, and Harbor construction while unrelated unknown
  engine keys retain current behavior.
- Test independent CLI overrides for all three fields.
- With paused Tokio time, prove exactly N model requests are allowed, approval time
  is excluded, active LLM/tool work is preempted, totals saturate safely, and
  missing token usage warns once.

### Runner and persistence

- Each budget kind emits one typed terminal event and leaves persisted state
  `Idle`.
- Mid-stream timeout preserves partial assistant text.
- Mid-tool timeout kills descendant processes and records cancelled outcomes.
- Token exhaustion before dispatch creates provider-valid tool history and
  starts no tool work.
- A follow-up prompt gets a fresh budget and does not replay stopped work.
- Multiple normal prompts do not share counters.
- Cancellation, shutdown, faults, approval, and queued agent switching retain
  existing behavior.
- Add named regression seeds for any bug found through a golden, manual repro,
  or property sweep.

### UI, headless, and integration

- Reducer and golden tests assert transcript preservation, idle composer,
  cleared busy/approval state, and the budget notice.
- Add a production-path benchmark/profile workload for the new terminal event;
  it changes a UI terminal state and cement/repaint shape.
- Add a tmux test proving exhaustion restores the composer, persists partial
  work, starts no further provider/tool work, and permits a later prompt.
- Validate v2 JSONL event ordering, payloads, schema conformance, exit code `3`,
  and absence of extra provider/tool requests.
- Update Harbor unit tests and its mock gate for v2 and the new arguments.

Run the required gates:

```text
cargo test -p pluto-engine
cargo test -p pluto-cli
cargo test -p pluto-tui --all-features --all-targets
PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants
cargo test -p pluto-cli --test tmux_interrupts -- --nocapture
cargo check -p pluto-cli --all-targets
cargo check -p pluto-tui --all-targets
cargo clippy -p pluto-cli -p pluto-tui --all-targets -- -D warnings
cargo fmt --check
rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src
```

Update authoring, architecture, headless, Harbor, and plan documentation. The
final source sweep must account for every `max_turns` match, including
`runner.rs:422`, `catalog.rs:349`, `pluto-cli/src/config.rs:301`, tests, and
stale active plans. Historical completed plans may retain the old name only when
clearly marked as historical.

## Assumptions

- The current uncommitted increase from 80 to 800 is superseded by this design;
  implementation replaces those edits rather than adding a second limit.
- Token caps are optional and best-effort because provider usage is not
  universal.
- Budget exhaustion is expected control flow, not `AgentError` or
  `AgentState::Faulted`.
- Budget counters are prompt-turn-local and are not restored after restart.
  Existing restart reconciliation persists interrupted work and requires a new
  prompt, which correctly starts a new budget.
- The unrelated existing formatting difference in
  `pluto-cli/src/bin/pluto-theme-watch.rs` is not part of this work; report it if
  it still blocks `cargo fmt --check`. (Since resolved by deleting that binary.)
