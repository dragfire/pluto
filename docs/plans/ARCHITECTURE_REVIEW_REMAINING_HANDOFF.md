# Architecture Review Remaining Work — Agent Handoff

## Status

Active handoff. This document describes the repository at commit `c959375` and
the remaining work from `ARCHITECTURE_CODE_QUALITY_REVIEW.md`. It is intentionally
actionable rather than a second architectural review. Move it to
`docs/plans/done/` or replace this status when the listed work ships.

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

### 1. Remove the fail-then-retry path when no runner is configured

Disposition: high-value usability fix; preserve the security invariant.

Today a default sandboxed call fails when no external runner exists. The model
must spend another LLM round requesting `execution = "host"`. Instead, classify
the original call as requiring approval when the selected execution policy has
no sandbox runner:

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

Required tests:

- no-runner sandboxed call emits one approval request without first emitting a
  tool failure;
- allow executes the retained command once;
- deny returns a tool result the model can recover from;
- stale approval ids remain inert;
- configured external runners do not request approval;
- headless records and denies the request.

### 2. Introduce typed engine errors at public boundaries

Disposition: fix before exposing `pluto-engine` to more frontends/protocols.

Current evidence:

- `pluto-engine/src/agent.rs::AgentRunner::set_model` returns `anyhow::Result`.
- `Tool::execution_requirement` and `Tool::execute` return `anyhow::Result`.
- `ToolError::Execution(anyhow::Error)` preserves no stable domain category.
- Provider/config/store failures are frequently converted to strings before
  entering `AgentInput::LlmFailed` or `AgentEvent::Error`.

Introduce small boundary-specific `thiserror` enums rather than one global
error enum. Candidate categories:

- `AgentError`: invalid state/input, provider unavailable, turn budget,
  persistence, channel closed.
- `ToolError`: unknown tool, invalid arguments, approval required/denied,
  execution timeout, output/process failure.
- `ProviderError`: authentication, transport, protocol, rate limit,
  unsupported provider.
- `ConfigError`: path/read/parse/validation with key/path context.

Keep `anyhow` in `pluto-cli` and attach context there. Do not convert every
internal helper at once; start at public/crate boundaries and preserve sources.

### 3. Extract context assembly/history policy from `AgentRunner`

Disposition: required before compaction, persistent memory, repository
exploration, or subagents.

Current evidence:

- `pluto-engine/src/agent.rs::spawn_llm_task` loads, trims, invalidates ledgers,
  builds the system message, and invokes the provider.
- `pluto-engine/src/agent.rs::trim_history` owns compaction policy.
- `ExecutionContext` owns read/artifact ledgers and `AgentRunner` coordinates
  invalidation when history is elided.
- Structured `ToolResultMetadata` already removed the worst concrete-tool
  parsing; preserve that improvement.

Extract a cohesive component such as:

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

### 4. Make model switching acknowledgement-based

Disposition: P2 now; fix before provider/model switching becomes dynamically
fallible or remote-controlled.

Current evidence:

- `pluto-cli/src/ui/command/dispatch.rs` updates the screen and emits both
  `SetModel` and `PersistPreferences` immediately.
- `pluto-cli/src/runtime/effects.rs` logs a rejected `runner.set_model` but the
  UI/config already contain the requested model.
- `pluto-engine/src/agent.rs::AgentRunner::set_model` validates and swaps later.

Desired flow:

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

### 6. Split `agent.rs` after the above boundaries stabilize

The file is large because it currently combines protocol types, the pure FSM,
history policy, task spawning, and orchestration. File size alone is not the
problem. A sensible eventual split is:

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
