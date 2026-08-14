# Implement the ACP Frontend

Implement Agent Client Protocol support for Pluto end to end.

Use `docs/plans/done/ACP_FRONTEND_PLAN.md` as design input, not unquestioned truth.
First audit it against the current repository and update it where the code has
moved on. Known stale assumptions include:

- `--agent-file` already exists and loads Markdown with `+++` TOML frontmatter.
- `pluto-engine::runtime` already provides shared runtime construction.
- Tool approval already uses the current execution-policy, grant-resolution,
  and approval FSM; do not add the obsolete `ToolApprover` design from the plan.
- Operation limits use `OperationBudget` and terminate with typed
  `BudgetExhausted` events.
- Headless events emit `pluto.events/v2`.
- The agent FSM and runner have been split into their current modules.
- Completed implementation plans belong in `docs/plans/done/`.

## Goal

Add a production-grade `pluto acp` frontend that serves Agent Client Protocol
over stdin/stdout and reuses `pluto-engine` without depending on TUI internals.

Required architecture:

```text
pluto-cli
    |
    +-- pluto TUI
    +-- pluto run
    +-- pluto acp
              |
              v
          pluto-acp
              |
              v
         pluto-engine
```

- Add `pluto-acp` as a workspace library crate.
- `pluto-cli` may depend on `pluto-acp`.
- `pluto-acp` may depend on `pluto-engine`.
- `pluto-acp` must not depend on `pluto-cli`, `pluto-tui`, ratatui, or
  crossterm.
- Expose one library entrypoint used by the `pluto acp` subcommand.
- Stdout is exclusively the ACP JSON-RPC transport. Send logs and diagnostics
  elsewhere; one stray textual write to stdout is a protocol defect.

## Verify the ACP API First

Before writing ACP integration code:

1. Inspect the actual current `agent-client-protocol` crate source or official
   primary documentation.
2. Pin an exact compatible version.
3. Verify the real server trait, async/Send requirements, initialization types,
   content-block variants, session update variants, permission request types,
   stop reasons, cancellation behavior, and stdio serving API.
4. Record the verified API assumptions in the updated plan or implementation
   comments. Do not infer signatures from the existing plan.

## Protocol Operations

Implement:

- `initialize`
- `session/new`
- `session/prompt`
- `session/cancel`
- `session/load`, if supported by the verified protocol version

Session behavior:

- Treat ACP `cwd` as the workspace root and enforce the existing workspace path
  policy.
- Build providers, tools, execution policy, agent catalog, and runner through
  `pluto-engine::runtime`; do not duplicate bootstrap logic.
- Give each ACP session its own runner task, event forwarder, durable history
  identity, cancellation lifecycle, and terminal signal.
- Support multiple sessions in one ACP process without sharing operation state.
- Cleanly shut down and join every session task when the connection closes.
- Never resume provider or tool execution implicitly when loading a persisted
  session.
- A prompt may have multiple text blocks; preserve their order with a
  deterministic separator.
- Reject unsupported content block types with a typed protocol error rather
  than silently dropping them.
- Support baseline text and resource-link prompt blocks. If the client
  advertises `fs.readTextFile`, use it to read file resource links so client
  buffers remain visible; keep terminal and unsupported MCP/additional-root
  capabilities unadvertised and reject those inputs according to the verified
  protocol contract.

Map engine events to ACP updates using the exact verified SDK types:

- Assistant text chunks.
- Reasoning/thought chunks when ACP supports them.
- Tool-call creation, start, success, failure, denial, and cancellation.
- Approval requests and decisions.
- Notices and nonterminal budget warnings.
- Normal completion.
- User cancellation.
- Operation-budget exhaustion.
- Engine/provider failure.

Preserve these invariants:

- A denied call does not abort sibling calls in the same batch.
- Permission resolution is scoped to the exact request and arguments the user
  reviewed.
- Session grants do not leak between ACP sessions.
- Cancellation kills live provider work, tool tasks, and descendant processes.
- Partial streamed text is durable before cancellation is acknowledged.
- Budget exhaustion is not reported as a generic engine fault.
- Loading a session restores transcript state but starts no provider request or
  tool execution.
- A new prompt after cancellation, budget exhaustion, or resume works normally.
- Tool results remain provider-valid: every assistant tool call receives a
  corresponding result, including cancellation and denial.
- Closing the ACP connection cannot leave detached session tasks or child
  processes.

## CLI Behavior

- Add `pluto acp` beside the existing interactive and `run` modes.
- Reuse the existing config path, state directory, agent catalog, model
  selection, reasoning effort, approval policy, and `--agent-file` behavior
  where applicable.
- Define and document ACP-specific arguments without copying the headless parser
  wholesale.
- Configuration errors must go to stderr before protocol serving begins.
- After serving begins, protocol-visible failures must use JSON-RPC/ACP
  responses or updates, not arbitrary stderr/stdout coupling.
- Preserve existing `pluto` and `pluto run` behavior.

## Testing Requirements

1. Protocol tests over in-memory duplex streams or spawned stdio:
   - Initialize and capability negotiation.
   - Create a session and stream a normal answer.
   - Tool-call lifecycle.
   - Permission allow-once, allow-session, and deny.
   - Cancellation during streaming.
   - Cancellation during a real descendant-producing shell command.
   - Operation-budget exhaustion.
   - Provider failure.
   - Unsupported content blocks.
   - Malformed and unknown-session requests.

2. Multi-session tests:
   - Two sessions make progress independently.
   - Cancelling one does not affect the other.
   - Workspace roots and approval grants remain isolated.
   - Connection shutdown joins both.

3. Resume test using a second ACP process and the same isolated state:
   - Restored transcript is emitted.
   - State is normalized to idle.
   - No provider request or tool work restarts.
   - A new prompt succeeds.

4. Stdout hygiene test:
   - Enable debug tracing.
   - Exercise a complete session.
   - Assert every stdout frame is valid protocol JSON and no log text appears.

5. CLI integration test:
   - Launch `pluto acp`.
   - Complete `initialize -> session/new -> session/prompt`.
   - Assert clean process shutdown and no orphan descendants.

## Documentation

- Update `docs/ARCHITECTURE.md` with the new crate and frontend data flow.
- Update user-facing CLI documentation with editor configuration and known v1
  limitations.
- Rewrite `docs/plans/ACP_FRONTEND_PLAN.md` so it describes the implementation
  that actually shipped, then move it to `docs/plans/done/`.
- Do not leave documentation claiming Pluto has only two frontends.
- Include a manual Zed setup and smoke-test procedure if Zed supports the
  verified ACP version.

## Verification Gates

```text
cargo test -p pluto-acp
cargo test -p pluto-engine
cargo test -p pluto-cli
cargo test -p pluto-tui --all-features --all-targets
cargo test --workspace
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src
```

Also run any new process-level ACP integration test separately with
`--nocapture`.

Inspect `pluto-cli/src/ui/profile.rs`, `pluto-cli/src/ui/bench.rs`, and
`pluto-cli/benches/`. This feature should not affect TUI hot paths; explicitly
state why no profiler workload is needed unless implementation changes shared
UI behavior.

Do not stop at crate scaffolding or protocol initialization. Finish a usable
prompt/tool/approval/cancel/resume flow, test it through the real CLI boundary,
and keep working until all in-scope gates pass or a concrete external blocker
is proven.
