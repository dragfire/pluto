# ACP frontend

## Status

Implemented. The ACP frontend is a production workspace member and is served
by `pluto acp` from the existing `pluto-cli` binary.

## Delivered architecture

```text
pluto-cli/runtime/acp.rs
        │ config, catalog, history, tracing
        ▼
pluto-acp
  ACP v1 handlers ── SessionRuntime ── pluto-engine::runtime::build
        │                 │                  │
        │                 ├─ event forwarder ── AgentEvent
        │                 ├─ tracked permission tasks
        │                 └─ joined engine/forwarder shutdown
        ▼
stdin/stdout JSON-RPC       pluto-engine AgentRunner + History
```

`pluto-acp` depends on `pluto-engine` and the exact-pinned
`agent-client-protocol = 2.0.0`; it does not depend on `pluto-cli`, ratatui, or
the TUI framework. `pluto-cli` owns configuration discovery, agent-file
loading, model selection, history paths, and tracing setup.

Each `session/new` or `session/load` creates an independent runtime. A prompt
is supervised outside the ACP dispatch loop so cancellation and concurrent
permission responses remain processable. Every spawned permission task is
owned by its session and aborted/joined during shutdown. `session/load` calls
`History::resume`, replays durable entries as ACP updates, and never restarts
provider or tool work left by an earlier process.

## Protocol decisions

The implementation advertises `session/load` and baseline text/resource-link
prompts. It rejects image, audio, embedded-resource, MCP-server, and
additional-directory input with typed `InvalidParams` errors because those
capabilities are not implemented. File resource links are resolved within the
canonical session `cwd` and read through `fs/read_text_file` when the client
advertises that capability, with a local workspace fallback. Terminal client
capabilities are not used; Pluto tools operate against the canonical session
`cwd`.

Engine events map to ACP message/reasoning chunks, tool lifecycle updates,
usage updates, notices, budget stop reasons, and JSON-RPC failures. Budget
exhaustion maps round trips to `MaxTurnRequests`, total tokens to `MaxTokens`,
and active time to the closest bounded-work stop reason available in ACP v1.

Host-bound tool approval uses one `session/request_permission` request per
retained call. The request carries the exact tool id and parsed arguments, and
offers allow-once, allow-for-session, and deny. ACP resolves calls with the
engine's `ApprovalCallResolved` input so decisions cannot leak between sibling
calls or sessions. Unknown, cancelled, malformed, and transport-failed
permission results deny the call.

The ACP SDK API was verified against the pinned local source before coding:
server mode is `Agent.builder().connect_to(transport)`, background work uses
`ConnectionTo::spawn`, outgoing permission requests use
`send_request(...).block_task()`, and `ContentBlock`/ACP enums are treated as
non-exhaustive. Stdout is reserved for the SDK transport; tracing is configured
to file/stderr by the CLI.

## Verification

The crate includes in-process duplex-channel coverage for handshake/session
creation, unsupported input, normal streamed text, client-mediated file
resource links, exact permission arguments, tool approval, durable load replay,
deterministic prompt block flattening, and unsupported prompt blocks. The engine
retains focused FSM and cancellation coverage for the per-call approval input
and descendant-process lifecycle.

The completed verification gates are:

- `cargo fmt --check`
- `cargo check --workspace --all-targets`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test -p pluto-acp`, `cargo test -p pluto-engine`, and
  `cargo test -p pluto-cli`
- `cargo test -p pluto-tui --all-features --all-targets`
- `cargo test --workspace`
- `cargo test -p pluto-cli --test acp_process -- --nocapture`
- the two existing tmux integration suites, run through the CLI test gate
- the `pluto-tui` boundary scan for application coupling

No profiler or benchmark workload changed: this feature is an ACP/CLI
transport boundary and does not add a TUI state, renderer path, repaint class,
or production UI hot-path allocation.
