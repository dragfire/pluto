# Pluto Architecture and Rust Code-Quality Review

## Status

Partially implemented. Findings and line references below describe the reviewed
snapshot, not necessarily the current tree. Subsequent commits removed the
panicking Google provider, made `max_turns` per operation, supervised runtime
shutdown, reconciled UI cancellation, consolidated provider construction, and
implemented the shell/approval boundary described in the two security
findings. Unresolved recommendations remain proposed; consult
`docs/ARCHITECTURE.md` for current behavior.

See also `EFFECT_INVERSE_PAIRING.md`, which covers a later pass over the same
class of finding — argument threading, unbounded global state, and unowned
background tasks — and records what was rejected as well as what was fixed.

## Executive assessment

Pluto has a credible core architecture: `pluto-engine` owns provider, tool, persistence, and agent-loop mechanics; `pluto-cli` owns bootstrap, terminal orchestration, reducer/effects, and rendering. The pure FSM transition, registry-backed providers/tools, bounded filesystem operations, structured UI reducer, and extensive deterministic UI tests are strong foundations.

The architecture is not yet safe or extensible enough for a production coding agent:

- The `bash` tool is described as sandboxed but executes an unrestricted host shell.
- Google is accepted by configuration and registered as a provider, but invoking it panics.
- Turn limits are counted for the lifetime of the session, not per user turn, eventually making a long session permanently unusable.
- Cancellation is represented inconsistently between the UI and engine, allowing a prompt submitted immediately after cancel to be silently dropped.
- Provider construction and configuration are split across several stringly typed match trees.
- Context management is embedded in `AgentRunner` and contains tool-specific knowledge of `read_file`.
- `pluto-engine`, despite being a library, erases most domain errors into `anyhow`.

Validation results at review time:

- `cargo fmt --check`: passed.
- `cargo clippy --workspace --all-targets -- -D warnings`: passed.
- `cargo test --workspace`: passed; 431 tests passed, 2 measurement/export tests ignored.
- The CI-equivalent `PROPTEST_CASES=1024 cargo test -p pluto-cli` sweep was not run because the standard workspace gate completed and this review made no UI changes.
- No profiler or benchmark changes were needed because the review was read-only.

## Architecture map

```text
CLI entry
  pluto-cli::runtime::run
           |
           +-- interactive -------------------------------+
           |                                             |
           |  bootstrap                                  |
           |    +-- EngineConfig / CliConfig             |
           |    +-- provider + tool registries           |
           |    +-- SqliteStore                          |
           |    +-- ExecutionContext / policy            |
           |    +-- AgentRunner                          |
           |                                             v
           |  terminal events --> UiState reducer --> UiEffect
           |                         ^                  |
           |                         |                  v
           |                    AgentEvent       ExecuteContext
           |                         ^                  |
           |                         +-------- AgentRunner
           |
           +-- headless
                +-- separate argument/config resolution
                +-- hard-coded OpenAI-compatible provider
                +-- AgentRunner
                +-- JSONL AgentEvent recorder

pluto-engine
  AgentRunner
    +-- HistoryStore --------> SqliteStore
    +-- LlmProviderRegistry -> dyn LlmProvider
    +-- ToolRegistry --------> dyn Tool
    +-- ExecutionContext ----> filesystem policy/read ledger
    |
    +-- actor loop
          |
          +-- spawn LLM stream task
          |      provider.stream(history, schemas)
          |      StreamEvent -> AgentEvent + AgentInput
          |
          +-- spawn concurrent tool tasks
                 ToolCall -> tool.execute
                          -> persisted Message
                          -> AgentEvent + AgentInput
```

Main interactive path:

```text
key/paste
  -> UiState::reduce
  -> UiEffect::SubmitPrompt
  -> ExecuteContext::execute
  -> AgentRunner::prompt
  -> AgentRunner::run_loop
  -> spawn_llm_task
  -> LlmProvider::stream
  -> StreamEvent
  -> AgentEvent
  -> UI reducer/model
  -> renderer
```

Tool continuation:

```text
StreamEvent::ToolCalls
  -> AgentInput::LlmCompleted
  -> AgentState::ExecutingTools
  -> spawn_tool_task per call
  -> ToolRegistry::execute_call
  -> persisted tool Message
  -> AgentInput::ToolCompleted/ToolFailed
  -> next LLM request when batch empties
```

Configuration path:

```text
~/.pluto/config.toml
  -> EngineConfig / CliConfig
  -> providers::build_registry
  -> tools::build_registry
  -> ExecutionPolicy
  -> AgentSpec
  -> runtime::session::assemble
```

Cancellation path:

```text
Ctrl-C
  -> UI immediately clears local busy state
  -> UiEffect::CancelAgent
  -> AgentInput::CancelRequested
  -> cancel LLM token or abort tool handles
  -> eventual LlmCancelled / immediate tool-state transition
  -> AgentEvent::PromptTurnCancelled
```

## Top findings

### [P0] `bash` is not sandboxed despite presenting itself as sandboxed

Disposition: **Fix now**

Evidence:

- `pluto-engine/src/tools/bash.rs`, `BashTool::execute`, lines 34–89.
- `pluto-engine/src/tools/bash.rs`, command construction, lines 48–60.
- `pluto-engine/src/tools/context.rs`, `ExecutionContext`, lines 91–123.
- `pluto-engine/src/tools/context.rs`, path confinement, lines 164–234.
- `docs/ARCHITECTURE.md` claims a `SecurityManager`, permissions, and sandbox enforcement that do not exist in the current execution path.

Problem:

`ExecutionContext` confines paths only when filesystem tools call its resolver. `BashTool` launches `sh -c <model-controlled command>` with the workspace merely set as `current_dir`. Its substring blacklist does not prevent arbitrary host filesystem access, alternative command spellings, network access, background processes, interpreters, or access to environment credentials not explicitly removed.

Why it matters:

This is a direct host safety-boundary failure. The default build agent has `ToolFilter::All`, and tool filtering is not execution isolation or invocation approval.

Recommended direction:

Introduce a real command-execution boundary:

```text
BashTool
   |
   v
CommandExecutor trait
   |
   +-- OS sandbox backend
   +-- approved external sandbox/runner
   +-- deliberately named UnrestrictedExecutor for explicit opt-in
```

The request should contain typed workspace, environment, timeout, network, and filesystem policy. The backend must enforce these constraints. Until a real sandbox exists, name unrestricted execution honestly and require explicit opt-in or approval.

Do not:

- Expand the blacklist.
- Attempt to parse shell grammar for safety.
- Treat `current_dir`, environment filtering, containers without policy, or filesystem-tool canonicalization as a shell sandbox.

### [P0] Google is a selectable production provider whose first invocation panics

Disposition: **Fix now**

Evidence:

- `pluto-engine/src/config.rs`, `ProvidersConfig::google`, lines 107–127.
- `pluto-engine/src/providers/mod.rs`, Google registration in `register_catalog` and `build_registry`, approximately lines 190–205 and 282–289.
- `pluto-engine/src/providers/google.rs`, `GoogleProvider::stream`, lines 20–28, calls `unimplemented!()`.

Problem:

Configuration and registry construction advertise Google as supported. Validation succeeds because the provider is registered, after which the recoverable `Result` boundary is bypassed by a panic.

Recommended direction:

Implement and test Google streaming fully, or remove it from accepted configuration and registry construction until it is operational. Registry membership should imply the provider is usable.

Do not:

- Replace the panic with a generic runtime error while continuing to present Google as supported.
- Add a capability boolean checked in another layer.

### [P1] `max_turns` is a session-lifetime budget, not a user-turn budget

Disposition: **Fix before expanding the agent subsystem**

Evidence:

- `pluto-engine/src/agent.rs`, `AgentRunner::run_loop`, lines 729–730, initializes `turns` once for the actor lifetime.
- The accepted-prompt path at lines 769–778 resets `tools_dispatched_this_turn`, but not `turns`.
- Lines 810–829 charge each entry into `AwaitingLlm` against the shared counter.
- `AgentState::Faulted + Prompt` cannot recover after exhaustion because the unchanged counter faults immediately again.

Problem:

Several ordinary prompts eventually exhaust a session permanently, independent of the complexity of the current request.

Recommended direction:

Create explicit per-operation state:

```text
Idle
  + Prompt
      -> ActiveTurn {
           llm_rounds,
           calls_dispatched,
           tools_dispatched,
           cancellation
         }
```

Reset the turn budget when an accepted user prompt begins a new operation. If a session-wide quota is later required, model it separately.

Do not:

- Merely increase the default.
- Reset on arbitrary fault transitions instead of accepted new operations.

### [P1] UI cancellation acknowledges completion before engine cancellation completes

Disposition: **Fix before expanding cancellation/background work**

Evidence:

- `pluto-cli/src/ui/state.rs`, `UiState::reduce_key`, lines 197–204, immediately clears local busy state.
- `pluto-engine/src/agent.rs`, `transition`, keeps `AwaitingLlm + CancelRequested` in `AwaitingLlm`.
- `pluto-engine/src/agent.rs`, `run_loop`, lines 794–799, only signals the LLM cancellation token.
- The engine reaches `Idle` later on `LlmCancelled`.
- `AgentRunner::prompt` reports queueing, not actor acceptance; prompts received while busy are dropped.

Problem:

After Ctrl-C, the UI accepts another prompt while the engine may still be busy. The channel can observe:

```text
CancelRequested
Prompt(new request)
LlmCancelled
```

The new prompt is then silently dropped.

Recommended direction:

Represent cancellation as an acknowledged protocol:

```text
Busy
  -> Cancelling
  -> Cancelled/Idle
```

Keep submission disabled, or explicitly queue one next prompt, until `PromptTurnCancelled` confirms readiness. Prefer prompt acceptance acknowledgements tied to an operation ID.

Do not:

- Add sleeps or debounce delays.
- Persist prompts before the actor accepts them.
- Mark the engine idle while the old task can still emit events.

### [P1] Permission and approval policy has no architectural home

Disposition: **Fix before enabling broader tools, MCP, or autonomous operation**

Evidence:

- `pluto-engine/src/agent.rs`, `ToolFilter`, lines 30–105, only supports all, none, or a name subset.
- `pluto-engine/src/tools/mod.rs`, `ToolRegistry::execute_call`, lines 61–75, dispatches directly.
- `pluto-engine/src/agent.rs`, `spawn_tool_task`, lines 1200–1270, goes directly from a model call to execution.
- `ExecutionPolicy` contains limits and secret exclusions, but no invocation authorization.
- `docs/ARCHITECTURE.md` depicts a nonexistent `SecurityManager` and `AwaitingToolConfirmation` state.

Problem:

Three distinct decisions are collapsed:

```text
tool advertised to model
tool allowed for this agent
tool authorized for this invocation
```

Only the first two exist.

Recommended direction:

Insert an authorization decision between validation and execution:

```text
ToolCall
  -> ToolCatalog validation
  -> AuthorizationPolicy::evaluate(call, context)
       +-- Allow
       +-- Deny(reason)
       +-- RequireApproval(ApprovalRequest)
  -> ToolExecutor
```

Use a closed decision enum and trait-based policy implementations for independently extensible deployment policies.

Do not:

- Put prompting inside tools.
- Leak UI types into `pluto-engine`.
- Treat `requires_confirmation: bool` on a tool as contextual authorization.

### [P1] Context management is embedded in the runner and coupled to `read_file`

Disposition: **Fix before adding compaction, memory, or exploration tools**

Evidence:

- `pluto-engine/src/agent.rs`, `spawn_llm_task`, approximately lines 995–1045, loads and trims history, repairs the read ledger, emits notices, constructs the system message, and invokes the provider.
- `TrimOutcome::elided_reads`, lines 1429–1450.
- `read_file_path`, approximately line 1585.
- `pluto-engine/src/tools/context.rs`, read ledger, lines 73–160.

Problem:

The generic agent runtime knows that a tool named `read_file` has a particular JSON argument and that eliding its output requires mutating a tool-owned cache.

Recommended direction:

Extract a context assembler:

```rust
struct PreparedContext {
    messages: Vec<Message>,
    notices: Vec<ContextNotice>,
    invalidations: Vec<ArtifactInvalidation>,
}
```

Persist structured metadata for re-fetchable tool outputs rather than rediscovering semantics from tool names and raw JSON.

Do not:

- Introduce a generic memory framework before extracting the current policy.
- Add per-tool callbacks to the trimmer.
- Make context compaction a provider concern.

### [P2] Provider registration is open at runtime but closed and duplicated at construction

Disposition: **Fix before adding another provider family**

Evidence:

- `pluto-engine/src/providers/mod.rs`, `LlmProvider` and registry, lines 90–110.
- `pluto-engine/src/config.rs`, `ProvidersConfig`, lines 107–127.
- `credential_environment`, approximately lines 120–145.
- `register_catalog`, lines 169–247.
- `build_registry`, lines 249–313.
- `pluto-cli/src/runtime/headless.rs`, lines 164–215, separately constructs an OpenAI-compatible provider and agent.

Problem:

Adding a provider requires editing configuration, credential exclusion, catalog dispatch, bare-provider registration, error text, and potentially headless bootstrap. Credential and endpoint construction are duplicated between registry paths.

Recommended direction:

Use a closed deserializable `ProviderKind` enum for built-ins and centralize credential, endpoint, and factory behavior. Retain `dyn LlmProvider` for provider mechanics.

Do not:

- Build a dynamic plugin ABI before an external provider ecosystem exists.
- Replace exhaustive built-in matches with traits solely for OCP.
- Keep raw strings where only known built-ins are accepted.

### [P2] `pluto-engine` erases domain errors at public boundaries

Disposition: **Fix before exposing the engine to more frontends**

Evidence:

- `pluto-engine/src/store/mod.rs`, all `HistoryStore` methods use `anyhow::Result`.
- `pluto-engine/src/providers/mod.rs`, `LlmProvider::stream` and `TokenStream` use `anyhow::Result`.
- `pluto-engine/src/tools/mod.rs`, `ToolError::Execution` wraps `anyhow::Error`.
- `pluto-engine/src/agent.rs` broadly uses `anyhow::Result`.
- `AgentInput::LlmFailed(String)` and `AgentEvent::Error(String)` flatten errors further.

Problem:

Authentication, rate limiting, context overflow, malformed protocol, cancellation, storage failure, policy denial, and invalid model output cannot be handled semantically.

Recommended direction:

Introduce focused `thiserror` enums at subsystem boundaries: `ProviderError`, `ToolError`, `StoreError`, `AgentError`, and `ConfigError`. Convert to `anyhow` in CLI entry points.

Do not:

- Create one project-wide error enum.
- Type every private helper error in one pass.
- Remove useful boundary context.

### [P2] Interactive task ownership is implicit and shutdown is abort-by-drop

Disposition: **Fix before background tasks or subagents**

Evidence:

- `pluto-cli/src/runtime/event_loop.rs`, lines 127–136, retains `_loop_task` but never awaits or cancels it explicitly.
- `spawn_message_bridge` and `spawn_tick_source`, lines 372–410, return no handles.
- UI shutdown, lines 273–289, returns without coordinating actor shutdown.
- `AgentRunner::run_loop`, lines 950–958, cleans up only after its input channel closes.
- Headless mode aborts `loop_handle` on terminal events, lines 282–312.

Problem:

Task lifecycle works through channel drops and runtime destruction rather than an encoded ownership protocol.

Recommended direction:

Make `RuntimeSession` own actor, bridge, and timer handles plus a cancellation token. Provide graceful shutdown that closes channels and joins tasks, with bounded abort escalation.

Do not:

- Put every handle behind `Arc<Mutex<_>>`.
- Build a general scheduler yet.
- Treat runtime destruction as normal lifecycle management.

### [P2] Model switching commits UI/config state before engine acceptance

Disposition: **Worth considering**, or fix before providers become dynamically fallible

Evidence:

- `pluto-cli/src/ui/command/dispatch.rs`, lines 207–214, mutates and cements `Screen.model` before emitting effects.
- `pluto-cli/src/runtime/effects.rs`, lines 83–90, only logs a failed `runner.set_model`.
- `PersistPreferences` can persist the rejected model.

Problem:

The status line and saved configuration can claim a model that the engine rejected and is not using.

Recommended direction:

Make model switching acknowledged. Update and persist UI state only after success, or emit a success/failure event containing the actual active model.

Do not:

- Assume catalog validation makes the operation infallible forever.
- Add an ad hoc rollback without obtaining the actual active model.

### [P2] Production architecture documentation materially contradicts the code

Disposition: **Fix now as documentation**

Evidence:

- `docs/ARCHITECTURE.md` describes `rustyline`, `termimad`, `SecurityManager`, `AwaitingToolConfirmation`, and obsolete state recovery.
- Current code uses Crossterm and a custom reducer/frame/renderer stack.
- No `SecurityManager` exists.
- `AgentState` contains `Idle`, `AwaitingLlm`, `ExecutingTools`, and `Faulted`.
- `AgentRunner::run_loop` comments at lines 707–713 call recovery an open item while lines 731–748 implement it.

Problem:

The documentation claims security and lifecycle boundaries that are absent or superseded.

Recommended direction:

Rewrite the architecture document from current code and label planned permission work as planned.

## What is already well designed

- `pluto-engine/src/agent.rs::transition` is a deterministic, heavily tested pure FSM transition.
- Token chunks are presentation events while phase/completion inputs drive control flow, avoiding persistence per token.
- `ToolCallId` is a useful domain newtype.
- `PromptDispatch` makes mock/live submission ownership explicit without a boolean flag.
- `Registry<dyn Tool>` and `Registry<dyn LlmProvider>` are justified runtime extension points.
- `ToolBatch` is emitted before concurrent calls start, avoiding completion-order races in the UI.
- Filesystem tools have strong canonicalization, digest guards, mutation locks, output limits, and symlink tests.
- `ProcessGroupGuard` is appropriate RAII for child-process cleanup.
- The UI reducer/effect split keeps model mutation separate from runtime effects.
- Renderer/backend/frame boundaries support deterministic testing.
- FSM, concurrency, cancellation, UI property/golden, virtual-terminal, tmux, profiling, and benchmark coverage is strong.
- History trimming preserves call/result boundaries, accounts for reasoning and tool payloads, and reports information loss.
- Exhaustive matches are generally used appropriately for closed internal protocols.

## OCP assessment

| Extension | Current mechanism | Assessment | Direction |
|---|---|---|---|
| New model on an existing endpoint | Catalog creates provider instances | Healthy | Keep configuration/composition |
| New built-in provider family | Trait at runtime, multiple config/factory matches | Genuine problem | Closed `ProviderKind` plus centralized factory; retain provider trait |
| New tool | `Tool` trait plus registry entry | Healthy | Keep trait/registration |
| Tool needing custom UI | `toolview` knows names/output formats | Moderate coupling | Add optional structured presentation metadata |
| New agent specification | `Agent` trait and `AgentSpec` | Partly over-abstracted | Keep composition; revisit when contextual behavior exists |
| New lifecycle state | Exhaustive enum changes | Appropriate closed world | Keep enums |
| New UI event/effect | Closed enums and executor matches | Appropriate closed world | Keep enums |
| New renderer/backend | Backend/frame interfaces | Healthy | Keep composition/traits |
| New slash command | Registry plus separate dispatch matches | Some duplication | Associate descriptor and handler before plugin commands |
| New config option | Serde DTO fields | Healthy while local | Use enums/newtypes for cross-cutting options |
| New protocol message | Provider parser to `StreamEvent` | Healthy if semantics fit | Extend transport-neutral enum carefully |
| New approval policy | No extension point | Genuine gap | Policy trait returning closed decision enum |
| Alternative UI | Engine event channel | Mostly healthy | Add supervised session API and typed errors |

Closed enums remain appropriate for `AgentState`, `AgentInput`, `AgentEvent`, `StreamEvent`, `UiEvent`, and `UiEffect`. Traits for individual variants would weaken exhaustiveness and navigation.

## DRY assessment

### Harmful conceptual duplication

- Provider credentials, endpoints, and construction repeat across `credential_environment`, `register_catalog`, and `build_registry`.
- Interactive and headless bootstrap separately resolve policies, provider construction, agent specs, and runtime assembly.
- Slash-command metadata is registered, then identities are mapped again through string constants and dispatch enums.
- TUI and headless consumers separately classify the complete `AgentEvent` enum. Their presentation should remain separate, but stable event terminality could be represented once.
- Default limits repeat between config functions and headless fallback construction.

### Harmless local duplication

- Provider-specific SSE parsing should remain local.
- Filesystem-tool argument DTO parsing should remain local.
- TUI and headless formatting should remain separate.
- Visual-mode render branches should not be unified merely because they emit similar lines.
- Explicit FSM transition arms are clearer than a generic transition-table framework.

### Premature abstractions to avoid

- A trait per FSM state or event.
- A provider plugin ABI before a real external ecosystem exists.
- A general tool-renderer object graph for the current built-ins.
- A project-wide memory framework before extracting current context assembly.
- Newtyping every string rather than identifiers and security-sensitive values.

## Agent-loop assessment

### Model lifecycle

The provider boundary is appropriately async and streaming. The stream task owns text/reasoning accumulation and saves partial content during cancellation and errors.

Weaknesses:

- Provider errors become strings.
- Provider selection goes through a poisonable `std::sync::RwLock`.
- Model switching updates some behavior dynamically while `max_turns` is captured once.
- Context policy, request construction, provider invocation, and cache invalidation share one task.

### Tool lifecycle

Concurrent batch execution, ID-keyed handles, and model-visible failed results are sound.

Weaknesses:

- No invocation authorization.
- Tool output is an unstructured `String`.
- `wait_with_output` buffers unbounded stdout/stderr before truncation and can exhaust memory.
- Aborted tool handles are not joined, so cleanup errors are unobserved.

### Conversation and context lifecycle

Persistence covers user, assistant, reasoning, tool calls, and tool results. Resume resets interrupted state and visually replays a bounded suffix.

Weaknesses:

- Context limits use a byte heuristic rather than provider-aware tokenization.
- There is no structured compaction or summary.
- The opening prompt is pinned while later corrections can be dropped.
- Context trimming understands `read_file` internals.
- Usage is emitted but not durably aggregated.
- `trim_reported` is runner-wide rather than explicitly operation/session scoped.

### Retries

There is no retry policy. That is acceptable initially, but typed provider errors are a prerequisite for safe retry decisions.

### Streaming and backpressure

Bounded channels provide backpressure. A stalled UI stops provider-stream consumption, and synchronous headless event flushing can throttle streaming. Those are defensible policies but should be explicit.

### Session persistence

The store interface is narrow and useful. Message writes and state transitions are separate, however, so crash consistency is best-effort. Durable background work will require explicit transaction boundaries.

## Rust-specific opportunities

1. Replace provider strings with `ProviderKind`; add `ModelId`, `SessionId`, and later `OperationId` at boundaries.
2. Replace string failure variants with typed engine errors.
3. Introduce structured `ToolOutput { content, metadata }`.
4. Add an `ActiveTurn` type containing counters, cancellation, task handles, and batch state.
5. Return prompt-acceptance acknowledgement from the actor.
6. Prefer actor-owned configuration changes over a poisonable shared `RwLock`.
7. Avoid cloning `ToolFilter::Subset(Vec<String>)` on repeated checks; use a borrowed/precompiled set for static specs.
8. Name stable dependency groups instead of relying on large constructors and `too_many_arguments` allowances.
9. Remove production `unwrap`/`expect` cases where paths, platform directories, configuration, logging setup, or lock poisoning can fail.
10. Give service types such as `GoogleProvider` private fields and validated constructors.

## Extensibility stress test

### 1. New native provider: Anthropic messages

Likely changes today:

```text
pluto-engine/src/config.rs
pluto-engine/src/providers/mod.rs module/factory/credentials/matches/error text
pluto-engine/src/providers/anthropic.rs
pluto-cli/src/runtime/headless.rs, if supported there
provider, registry, config, and protocol tests
```

The execution trait is open, but configuration/factory construction and message modeling are under-abstracted. Generic `Message` currently permits role/field combinations that may be invalid for specific protocols.

### 2. MCP-style tools

Likely changes today:

```text
pluto-engine/src/tools: MCP client and adapters
bootstrap/session: discovery and server lifecycle
agent.rs: approval, cancellation, structured results
UI model/toolview: presentation
config: server and policy definitions
headless: matching setup
```

`dyn Tool` is a useful base, but dynamic schemas conflict with `description() -> &'static str`, remote lifecycles lack supervision, and results/authorization are too narrow.

### 3. Subagents with background execution and structured planning

Likely changes today:

```text
AgentState / AgentInput / AgentEvent
AgentRunner task ownership and cancellation tree
HistoryStore parent/child persistence
UI model/reducer/renderer
headless event schema
configuration and resource policy
```

The current loop assumes one foreground operation, one LLM task, and one tool batch. The prerequisite is an explicit supervised operation/task model, not merely a subagent trait.

## Recommended refactoring sequence

### Step 1

Disable or remove Google registration until a tested implementation exists. Add a test that every accepted provider can perform a non-panicking request against a fake endpoint.

### Step 2

Make shell authority honest and safe. Introduce `CommandExecutor`, require explicit unrestricted mode until a real sandbox exists, and bound stdout/stderr while reading rather than after `wait_with_output` completes.

### Step 3

Correct operation lifecycle:

- Reset LLM-round counters per accepted prompt.
- Add a `Cancelling` UI/engine protocol.
- Acknowledge prompt acceptance.
- Add multi-prompt turn-budget and cancel-then-submit regression tests.

### Step 4

Introduce typed provider, tool, store, configuration, and agent errors at public engine boundaries. Convert them to `anyhow` only in CLI entry points.

### Step 5

Centralize built-in provider metadata and construction around `ProviderKind`. Remove duplicated catalog/bare-provider credential and endpoint logic. Reuse the factory from headless mode where practical.

### Step 6

Extract `ContextAssembler` from `spawn_llm_task`, preserving current trimming behavior exactly. Return structured notices and invalidations.

### Step 7

Add structured tool result metadata. Remove `read_file` name and JSON parsing from `agent.rs`.

### Step 8

Add an invocation-authorization boundary returning `Allow`, `Deny`, or `RequireApproval`. Integrate it before tool spawning.

### Step 9

Create a supervised `RuntimeSession` owning and joining actor, bridge, timer, and future background tasks. Define graceful shutdown and bounded abort escalation.

### Step 10

Reconcile documentation with code and split `agent.rs` by cohesive responsibility only after the boundaries are established:

```text
agent/spec.rs
agent/protocol.rs
agent/fsm.rs
agent/runner.rs
context/history.rs
```

## Final verdict

### Is the current architecture healthy?

Partly. The UI architecture, registries, filesystem tools, persistence interface, and pure FSM are healthy. Execution security and several lifecycle semantics are not production-ready.

### Three biggest architectural risks

1. Unrestricted shell authority presented as sandboxed.
2. Operation lifecycle ambiguity: session-lifetime turn budget, cancellation race, and implicit task supervision.
3. Policy/mechanism coupling in `AgentRunner`, especially context trimming, concrete-tool cache invalidation, missing authorization, and string errors.

### What should be left alone

- Closed enums and exhaustive matches for FSM/UI protocols.
- Runtime `dyn Tool` and `dyn LlmProvider` registries.
- The reducer/effect UI split.
- Explicit concurrent tool batching.
- Local provider parsers.
- Current tested history-trimming behavior while moving it behind a better boundary.

### What must be fixed before significant growth

- Shell isolation and authority.
- Google’s panic path.
- Per-operation turn accounting.
- Cancellation acknowledgement.
- Typed engine errors.
- Provider factory consolidation.
- Context-policy extraction.
- Tool authorization and supervised task ownership.

### Where the code is over-engineered

- The `Agent` trait claims dynamic behavior but currently exposes synchronous, context-free getters and has `AgentSpec` as the only production implementation.
- Model switching rebuilds `Arc<dyn Agent>` through a closure and lock when the product operation is primarily provider/model plus context-budget selection.
- Some command infrastructure is more general than the current built-ins while dispatch still uses a second hard-coded match.
- Several speculative `#[allow(dead_code)]` placeholders remain without consumers.

### Where the code is under-abstracted

- Command execution and sandboxing.
- Invocation authorization and approval.
- Provider kind/factory/configuration.
- Typed domain errors.
- Per-operation lifecycle and task supervision.
- Context assembly and compaction.
- Structured tool output and artifact metadata.
- Stable identifiers for sessions, models, providers, and operations.

The architecture should evolve incrementally rather than be rewritten. The core actor, reducer, and registry choices are viable; truthful security and operation boundaries should precede new capabilities.
