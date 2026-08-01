# Progress

## Goal

Build a headless, event-driven `AgentRunner` FSM with configurable agent
behavior, then refactor the inline/scrollback CLI renderer to consume
`AgentEvent` values directly.

## Current State

### Completed

- Added SQLite schema versioning through `schema_meta` and a v1 migration.
  Existing `agent_states` data is recreated with `AgentState::Idle` as its
  default value.
- Introduced FSM scaffolding in `pluto-engine/src/agent.rs`:
  - `AgentState`: `Idle`, `AwaitingLlm { phase: LlmPhase }`,
    `ExecutingTools { pending: HashSet<ToolCallId> }`, and `Faulted(String)`.
  - `AgentInput`: public-facing `Prompt(String)` and `CancelRequested`, plus
    internal LLM and tool lifecycle inputs.
  - Streaming text and reasoning chunks remain `AgentEvent` values, not FSM
    inputs.
  - `transition()` uses one outer match arm per state, with no-op fallbacks
    for irrelevant inputs. Its actual transitions are still `todo!()`.
- Amended decision D8: collapsed the `Thinking`/`Streaming`/`Reasoning`
  triad into a single `AwaitingLlm { phase: LlmPhase }` state
  (`LlmPhase::Connecting | Streaming | Reasoning`). The three states shared
  five of six transition arms; the CLI never reads `AgentState` (it renders
  from `AgentEvent`), so the split was a rendering concern leaked into the
  control-flow type. `StreamingStarted`/`ReasoningStarted` are now phase
  updates sent on every reason↔assistant switch (interleaving is legal, no
  longer a silent drop). Phase changes are same-variant and not persisted
  (D2). Also: `ToolCompleted`/`ToolFailed` carry `ToolCallId` (was
  `String`), and `Faulted` keeps the first error instead of overwriting on
  a late `LlmFailed`.
- Renamed the engine type from `Agent<H>` to `AgentRunner<H>` and added the
  headless `prompt()` and `cancel()` API. The input channel is private.
- Added an agent behavior abstraction:
  - `Agent` trait for name, provider, system prompt, allowed tools, and turn
    limit.
  - TOML-friendly `AgentSpec` implementation of that trait.
  - `ToolFilter::{All, Subset(Vec<String>), None}` with an `is_allowed()`
    helper.
  - Reserved built-in names: `build` and `plan`.
- Added custom TOML serialization/deserialization for `ToolFilter`:

  ```toml
  tools = "all"
  tools = "none"
  tools = ["read_file", "bash"]
  ```

  Unknown string values are rejected. Omitting `tools` defaults to `all`.
- Added `ToolCallId` in `pluto-engine/src/providers/mod.rs`, including `Eq`,
  `Hash`, constructors/conversions, and use in `ToolCall`.
- Added `EngineConfig.agents` and `AgentConfig.active`; active agent resolution
  is not implemented yet.
- Updated the CLI to use `AgentRunner`, `prompt()`, and `cancel()` instead of
  constructing or sending `AgentInput` values. It currently uses a temporary
  inline `build` `AgentSpec`.
- Moved tool authorization to the intended actor boundary:
  - `run_loop` must filter `LlmCompleted { calls }` with
    `self.spec.allowed_tools().is_allowed(&call.name)` before transitioning or
    spawning tool work.
  - A disallowed call emits `AgentEvent::Error` and faults the agent.
  - `spawn_tool_task` assumes its input has already been authorized and does
    not repeat the permission check.
- Updated `docs/FSM_REFACTOR_PLAN.md` and `docs/UI_REFACTOR_PLAN.md` for the
  event-driven architecture and pre-spawn tool filtering rule.
- Updated FSM tests for `Prompt`, stream/reasoning lifecycle inputs,
  `ToolCallId`, and `AgentRunner`.
- Added eight passing `ToolFilter` tests covering `is_allowed`, TOML parsing
  for all variants, defaults, and invalid values.
- Added a `--mock` dev vehicle for TUI work while the engine is scaffolding:
  `main.rs` boots with an in-memory store and an empty provider registry and
  spawns `mock::mock_engine` (in `pluto-cli/src/mock.rs`) instead of
  `run_loop`. The mock answers prompts with scripted `AgentEvent` sequences
  (streaming, reasoning→reply, tool call, mid-stream failure) at the same
  channel boundary as the real engine.
- Completed the CLI UI value pipeline:
  - `Screen` owns display state and consumes `AgentEvent` values.
  - Pure `layout` produces `Frame` values with exact physical row counts.
  - Pure `repaint` produces `TermOp` values executed by `StdoutSink`.
  - `VirtualTerminal` tests terminal behavior without escape-sequence
    assertions.
  - The mock engine now emits all scripted scenarios and supports cancellation.
- Added absolute-timestamp JSONL mock fixtures with interactive
  (`--mock-fixture`) and autonomous (`--mock-playback`) modes, including
  complex streaming/tool/Unicode and cancel/recovery scenarios.

### Verification

- `cargo check --workspace --tests` passes.
- `cargo test --workspace` passes; 28 FSM tests remain ignored because their
  corresponding implementation bodies are deliberate `todo!()` scaffolding.

## Design Decisions

- `AgentRunner<H>` owns execution infrastructure: history, provider and tool
  registries, channels, execution context, state loop, and task spawning.
- `Agent` owns behavior configuration: provider selection, system prompt, tool
  permissions, and maximum turns.
- `AgentSpec` is the serde/TOML adapter. Rust callers may implement `Agent`
  directly for custom behavior.
- All agents use one FSM. Differences are expressed by behavior configuration,
  rather than specialized state machines.
- The engine remains frontend-agnostic: it receives prompts and cancellation,
  rather than terminal-specific user input.
- `spawn_llm_task` owns streamed-text accumulation and history persistence;
  `AgentEvent::TextChunk` and `AgentEvent::ReasoningChunk` render live output.
- State persistence occurs only when the state variant changes.
- The CLI UI is event-driven and value-based: `AgentEvent` updates `Screen`,
  `layout` produces a `Frame`, and `repaint` produces `TermOp` values for a
  `TermSink`. There is no CLI-side `AgentPhase` or parallel engine FSM.
- Methods spawning background tasks retain `self: &Arc<Self>` so spawned tasks
  can own a cloned `Arc` safely.

## Remaining Work

1. Implement `AgentSpec::build()` and `AgentSpec::plan()`.
2. Implement active-agent resolution:
   - Resolve reserved built-ins before custom specs.
   - Select `config.agent.active`.
   - Validate unique custom names and reject reserved-name collisions.
3. Implement all actual `transition()` bodies and enable their ignored tests.
4. Implement `run_loop` actor bookkeeping:
   - Apply pre-transition tool filtering.
   - Persist state changes.
   - Track cancellation tokens and pending tool handles.
   - Dispatch LLM/tool tasks and enforce the max-turn limit.
5. Implement `spawn_llm_task`:
   - Resolve the selected provider.
   - Inject the agent system prompt.
   - emit stream/reasoning events and lifecycle inputs.
   - Save partial or complete output on cancellation, failure, and completion.
6. Implement `spawn_tool_task`; calls reaching it have already passed the tool
   filter.
7. Verify cooperative cancellation against the completed engine FSM when its
   `run_loop` implementation lands. The UI currently requests cancellation
   through `AgentRunner::cancel()` and the mock mode exercises the local reset.

## Important Files

- `pluto-engine/src/agent.rs`: agent trait/specification, FSM, runner, and
  task/run-loop scaffolding.
- `pluto-engine/src/config.rs`: agent configuration.
- `pluto-engine/src/providers/mod.rs`: `ToolCallId` and provider abstractions.
- `pluto-engine/src/store/sqlite.rs`: state-schema migration.
- `pluto-engine/tests/agent_fsm_test.rs`: active `ToolFilter` tests and ignored
  FSM implementation tests.
- `pluto-cli/src/main.rs`: temporary inline build specification and runner API
  use.
- `pluto-cli/src/app.rs`: minimal driver lifecycle state.
- `pluto-cli/src/ui/model.rs`: value-based screen model and event transitions.
- `pluto-cli/src/ui/view.rs`: pure model-to-frame layout.
- `pluto-cli/src/ui/term.rs`: terminal operation IR, stdout sink, and virtual terminal.
- `docs/FSM_REFACTOR_PLAN.md`: FSM implementation plan.
- `docs/UI_REFACTOR_PLAN.md`: CLI event-driven UI plan.
