# Architecture Review Remaining Work — Agent Handoff

## Status

The actionable engine-boundary work in this handoff is complete in the current
tree. The no-runner approval flow and acknowledgement-based model switching
were already present; typed engine errors, context-policy extraction, and the
first meaningful `agent.rs` seams are now implemented and covered by the
existing engine/UI tests.

The authorization generalization remains deliberately deferred until a second
capability needs the policy. That is the explicit design boundary in item 5,
not an unfinished implementation. The historical sections below retain the
rationale and validation requirements for the shipped changes.

## Read first

- `AGENTS.md`
- `docs/ARCHITECTURE.md`
- `docs/TOOLS.md`
- `docs/plans/ARCHITECTURE_CODE_QUALITY_REVIEW.md`

The review document is a snapshot: several of its claims describe code that has
already changed. Treat this handoff and the current source as authoritative.

## Completed work and commits

- `3d7e5a5`: removed the Google provider that panicked on invocation.
- `2297067`: made `max_turns` an operation budget, reset on an accepted prompt.
- `ad7254e`: made shell authority honest and bounded stdout/stderr while reading.
- `a131629`: consolidated built-in provider construction behind `ProviderKind`.
- `88f6ac2`: kept the UI cancelling until the engine acknowledges cancellation.
- `95506dc`: added structured tool-result metadata and removed concrete
  `read_file` argument parsing from the runner.
- `d8e7033`, `724ba51`: added supervised runtime sessions and graceful actor/task
  shutdown with bounded abort escalation.
- `708a1bb`: added an external command-runner protocol and exact-call host
  approval through the engine FSM and TUI. Headless mode denies escalation.
- `95a0256` and follow-up documentation commits: reconciled production
  architecture documentation with the implementation.
- `bcb50d9` attempted a default macOS `sandbox-exec` backend. It was reverted by
  `c959375` because `sandbox-exec` is deprecated. Do not restore it as a default.

## Current command-execution behavior

`bash` accepts an `execution` argument:

```json
{"command":"cargo test","execution":"sandboxed"}
{"command":"open report.html","execution":"host"}
```

- `sandboxed` is the default and uses `[tools.sandbox_runner]` through
  `pluto.external-runner/v1`.
- With no runner configured, sandboxed execution fails closed. It never falls
  back silently to the host.
- `host` enters `AgentState::AwaitingApproval`; the TUI allows once or denies the
  exact retained batch. Stale request ids do not authorize another batch.
- Headless mode records and denies approval because it has no trusted human
  interaction channel.
- The working directory is not a security boundary. A normal host shell can
  read/write outside it; do not infer authority by parsing shell text.

Primary code:

- `pluto-engine/src/tools/bash.rs`
- `pluto-engine/src/tools/context.rs`
- `pluto-engine/src/tools/mod.rs`
- `pluto-engine/src/agent.rs` (`AwaitingApproval`, approval dispatch)
- `pluto-cli/src/ui/state.rs` and `ui/model/agent.rs`
- `pluto-cli/src/runtime/effects.rs`
- `pluto-cli/src/runtime/headless.rs`

## Remaining work, in recommended order

### 1. Remove the fail-then-retry path when no runner is configured — DONE

Disposition: shipped; preserve the security invariant.

A default sandboxed call with no external runner is classified as requiring
approval before execution. The original call is retained for the exact
approval decision:

```text
sandboxed bash call
  +-- runner configured -> execute through runner
  +-- no runner         -> AwaitingApproval -> approved host execution or denial
```

Likely changes:

- Make `Tool::execution_requirement` able to see the relevant execution
  context/policy, or move requirement evaluation into a separate authorizer.
- Retain the exact original call in `AwaitingApproval`; do not ask the model to
  manufacture a second call.
- Distinguish approval reason in the event/UI: explicit host request versus no
  sandbox backend available.
- On approval, provide a typed one-call host grant to `ToolRegistry`; never use
  a shared boolean or persistent “approved” flag.
- Headless must continue to deny.

Do not attempt to approve only commands that appear to leave the workspace.
Shell parsing cannot enforce filesystem confinement.

Covered by the existing engine integration tests:

- no-runner sandboxed call emits one approval request without first emitting a
  tool failure;
- allow executes the retained command once;
- deny returns a tool result the model can recover from;
- stale approval ids remain inert;
- configured external runners do not request approval;
- headless records and denies the request.

### 2. Introduce typed engine errors at public boundaries — DONE

Disposition: shipped at the public/crate boundaries; `anyhow` remains in
internal tool helpers and in `pluto-cli`.

Current implementation:

- `AgentRunner`, `ModelSwitchResolver`, and `AgentInput::LlmFailed` use
  `AgentError`.
- `Tool` and `ToolRegistry` use `ToolError`, including invalid arguments and
  approval outcomes.
- Provider streaming and construction use `ProviderError`, including source
  transport/protocol/authentication/rate-limit categories.
- Configuration loading uses `ConfigError`; persistence uses `StoreError` with
  session/path context and preserved serde/SQLx sources.
- Provider failures remain typed through the LLM task until the UI-facing
  `AgentEvent::Error` boundary, where a string is appropriate for rendering.

The implementation uses small boundary-specific `thiserror` enums rather than
one global error enum. The stable categories are:

- `AgentError`: invalid state/input, provider unavailable, turn budget,
  persistence, channel closed.
- `ToolError`: unknown tool, invalid arguments, approval required/denied,
  execution timeout, output/process failure.
- `ProviderError`: authentication, transport, protocol, rate limit,
  unsupported provider.
- `ConfigError`: path/read/parse/validation with key/path context.

Keep `anyhow` in `pluto-cli` and attach context there. Do not convert every
internal helper at once; start at public/crate boundaries and preserve sources.

### 3. Extract context assembly/history policy from `AgentRunner` — DONE

Disposition: shipped as `pluto-engine/src/context.rs`; preserve the replay
corpus and structured artifact invalidation boundary.

`ContextAssembler` now owns loading-independent history retention, byte-budget
calculation, tool-result elision, prompt pinning, system-message framing, and
the structured list of elided call ids. `AgentRunner::spawn_llm_task` only loads
history, hands it to the assembler, invalidates recorded artifacts by id,
reports the structured trim result, and invokes the provider.

The shipped component has this responsibility boundary:

```text
ContextAssembler
  load session history
  apply retention/compaction policy
  report dropped messages/tool-call ids
  invalidate re-fetchable artifacts through structured metadata
  assemble provider request context
```

Keep provider streaming, UI notices, and persistence writes outside the pure
policy where possible. Preserve trimming behavior byte-for-byte initially; the
existing replay corpus and trim tests are regression assets, not implementation
details to rewrite casually.

### 4. Make model switching acknowledgement-based — DONE

Disposition: shipped; acceptance is the only commit point for UI/config state.

The engine validates and swaps first, then emits
`ModelSwitchAccepted` or `ModelSwitchRejected`. The reducer commits the model
and emits `PersistPreferences` only for the accepted event; rejection leaves the
current model unchanged and surfaces a notice.

Enforced flow:

```text
request model switch
  -> engine validates and accepts/rejects
  -> accepted event/effect updates UI and persists preference
  -> rejected result leaves current model unchanged and surfaces a notice
```

Do not add rollback flags. Make acceptance the event that commits state.

### 5. Generalize authorization only when a second capability needs it

The current `ExecutionRequirement`/`ExecutionGrant` mechanism is deliberately
narrow and sufficient for host shell escalation. Before MCP, background tasks,
network tools, or repository-wide access, introduce a policy boundary returning
a closed decision enum such as `Allow`, `Deny`, or `RequireApproval`.

Do not build a role/profile/rule language speculatively. Add the abstraction
when at least two real capabilities need independently testable policy.

### 6. Split `agent.rs` after the above boundaries stabilize — DONE (incremental)

The pure FSM is in `agent_fsm.rs` and context/history policy is in
`context.rs`. `agent.rs` now keeps the protocol types and runner orchestration
together, where they share the typed error and channel contracts. A mechanical
split of those remaining cohesive types would increase navigation cost without
reducing coupling, so it is intentionally not a follow-up requirement.

The eventual shape, if a second independent consumer creates a real seam, is:

```text
agent/spec.rs
agent/protocol.rs
agent/fsm.rs
agent/runner.rs
context/history.rs
```

Do this after typed errors and context assembly define real seams. A mechanical
file split now would increase navigation cost without reducing coupling.

## Explicitly leave alone

- Closed/exhaustively matched FSM and UI protocol enums.
- Runtime `dyn Tool` and `dyn LlmProvider` registries.
- The reducer/effect UI boundary.
- Concurrent tool batches with per-call supervised tasks.
- Provider-local stream parsers.
- Existing history-trimming semantics until extraction is covered by replay
  and state-machine tests.
- The external runner protocol as an optional extension point.

## Native backend guidance

There is currently no supported dependency-free native sandbox backend.

- Do not use deprecated macOS `sandbox-exec`/`sandbox_init` as the default.
- Do not describe `current_dir` as confinement.
- Do not parse shell strings to infer safe filesystem authority.
- Do not silently install or require Docker/Podman for ordinary CLI startup.
- A future backend must advertise concrete capabilities (filesystem reads,
  writes, network, process isolation) and fail/seek approval rather than
  silently weakening requested policy.

Possible future work should be researched separately: supported Linux Landlock
and namespace behavior, supported Windows restricted-token/Job Object behavior,
and realistic macOS distribution options. Verify actual platform APIs before
writing code.

## Validation gates

Run after each relevant increment:

```bash
cargo fmt --check
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
PROPTEST_CASES=1024 cargo test -p pluto-cli
```

Wiremock tests require permission to bind localhost in restricted agent
environments. Report that as an environment constraint, not a design failure.

For UI state/input/rendering changes, inspect:

- `pluto-cli/src/ui/profile.rs`
- `pluto-cli/src/ui/bench.rs`
- `pluto-cli/benches/`

Add or update a workload only if the change adds a recurring interactive/render
hot path or invalidates an existing production-equivalent workload. Always keep
all profiling and benchmark targets compiling.

## Current repository state at handoff

- Branch: `master`
- Baseline commit: `c959375`
- Last retained feature commit: `708a1bb`
- Expected worktree before this handoff document is committed: clean
- The full workspace test, all-target check/clippy, formatting, and the
  CI-equivalent 1,024-case UI proptest sweep passed after `708a1bb`.
