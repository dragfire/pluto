# ACP support via a `pluto-acp` workspace member

## Status (superseded in part)

`--agent-file` is **implemented**, and not as this plan assumed. It takes a
Markdown file with a `+++` TOML frontmatter block, not a bare `[[agents]]` TOML
`AgentSpec` — a system prompt is prose and does not belong in a TOML string. The
loader is `pluto-engine/src/agent/markdown.rs`, reached through
`AgentCatalog::builder().with_file(..)`; see `docs/AGENTS_AUTHORING.md`. Phase 4
below therefore needs only the `pluto acp` subcommand wiring, not the flag or
the loader. The `ToolApprover` seam in Phase 1 is still unbuilt.


**Status:** not started. Describes future work.

## Context

Pluto today has exactly two ways in: the ratatui TUI (`pluto`) and a one-shot
non-interactive runner (`pluto run`, `pluto-cli/src/runtime/headless.rs`) that
emits `pluto.events/v1` NDJSON to a file. Neither lets an editor drive Pluto as a
long-lived agent subprocess.

The Agent Client Protocol (JSON-RPC 2.0 over stdio) is the standard for that.
Implementing it makes Pluto usable from Zed and any other ACP client without a
bespoke integration per editor — and it gives the repo a second real frontend,
which is the only honest test of whether `pluto-engine` is actually
frontend-neutral.

Alongside it, `--agent-file` lets a user point any frontend at a single-agent
TOML file instead of editing `~/.pluto/config.toml`, so agent definitions can
live in a repo and be swapped per invocation.

**The crate layout holds up.** `pluto-engine` already owns the entire turn:
`AgentRunner::run_loop` does streaming, tool dispatch, cancellation, and history
persistence over mpsc channels, and its doc comments already frame
`prompt()`/`cancel()` as "public API for frontends (D9)". `pluto-cli` owns only
assembly and presentation. A new `pluto-acp` depending on `pluto-engine` keeps
the graph acyclic per `docs/plans/exploration/00-overview.md`, and keeps
ratatui/crossterm out of an editor subprocess.

Decisions taken:
- Build the engine-level tool-approval hook **first**, then wire
  `session/request_permission` on top. Auto-approving tool calls inside an editor
  was rejected.
- `pluto-acp` is a **library**; `pluto-cli` gains a `pluto acp` subcommand that
  delegates to it (mirrors the existing `pluto run`). One installed binary.
- `--agent-file` is **TOML matching the existing `[[agents]]` block**, i.e. one
  `AgentSpec`, which already derives `Deserialize`.

## Verify before writing code

`agent-client-protocol` is at 2.0.0 (2026-07-23) and reorganised from the 0.x
API; `docs.rs/.../trait.Agent.html` now 404s. Before Phase 3, read the actual
crate source / `agent-client-protocol-cookbook` and pin an exact version in
`Cargo.toml`. Two things specifically decide the shape of Phase 3:

1. Whether the `Agent` trait is `#[async_trait]` or `#[async_trait(?Send)]`. If
   `?Send`, the ACP dispatch loop runs on a `LocalSet` on the main thread and the
   ACP layer must never hold non-`Send` state across a call into the engine —
   all engine interaction goes through channels and `Arc<AgentRunner>`.
2. The exact `SessionUpdate` / `ToolCallUpdate` variants and `StopReason` values,
   which fix the mapping table in Phase 3.

Filesystem is settled: ACP filesystem access is capability-gated
(`clientCapabilities.fs.readTextFile/writeTextFile`), not mandatory. v1 does
**not** use it — tools keep going through `ExecutionContext` directly against the
session `cwd`. Known limitation to document: unsaved editor buffers are invisible
to the agent. Same for `terminal/*`: not implemented, `bash` runs in-process.

## Phase 1 — Tool approval hook in `pluto-engine`

The gap: `spawn_tool_task` (`pluto-engine/src/agent.rs:1159-1240`) goes
`ToolStarted` → `tools.execute_call(...)` → `ToolResult` with no interception
point. `docs/ARCHITECTURE_PERMISSIONS.md` designs a `SecurityManager` that was
never built; this phase adds only the seam it needs, not the whole design.

In `pluto-engine/src/agent.rs`:

```rust
#[derive(Debug, Clone)]
pub enum ToolDecision {
    Allow,
    Deny { reason: String },
}

#[async_trait]
pub trait ToolApprover: Send + Sync + std::fmt::Debug {
    async fn approve(&self, call: &ToolCall) -> ToolDecision;
}

#[derive(Debug)]
pub struct AutoApprove;   // default; preserves today's behaviour exactly
```

- `AgentRunner::with_approver(Arc<dyn ToolApprover>)`, a builder mirroring the
  existing `with_model_switching` (`agent.rs`).
- Call site: inside `spawn_tool_task`, between the `ToolStarted` emit and
  `execute_call`.
- **A denial is not an `Err`.** Per `docs/ARCHITECTURE_PERMISSIONS.md`, a rejected
  call must emit `AgentEvent::ToolResult { status: ToolStatus::Err, output:
  reason }` and send `AgentInput::ToolFailed`, so the model sees the refusal and
  the batch continues. Aborting the batch is the bug to avoid.
- Update the `spawn_tool_task` doc comment, which currently asserts "No
  permission check is performed here."
- Cancellation during an in-flight approval is already covered: the await sits
  inside the spawned task whose `JoinHandle` `run_loop` aborts.
- Known v1 behaviour: a batch of N calls issues N *concurrent* approvals, one per
  spawned task. Acceptable — ACP clients handle concurrent
  `session/request_permission`. Note it in the trait doc rather than serialising.

The typed turn-limit event this phase originally proposed has already shipped,
in a more general form: `docs/plans/done/PROMPT_TURN_BUDGET_REDESIGN_PLAN.md` replaced
the `max_turns` fuse with a per-prompt-turn budget, and exhaustion now emits
`AgentEvent::BudgetExhausted { kind, limit, usage }` rather than an
`AgentEvent::Error` for ACP to string-sniff. Map `BudgetKind::ModelRequests` to
`StopReason::MaxTurnRequests`; the other kinds have no exact ACP counterpart and
should map to the closest general stop reason rather than being reported as
errors.

`pluto-cli` and `pluto run` are unaffected behaviourally: neither calls
`with_approver`, so both get `AutoApprove`.

## Phase 2 — Extract shared bootstrap into `pluto-engine`

### Status

Shipped in part: `pluto-engine::runtime` now constructs interactive and headless
providers, tools, execution policy, agent resolution, runner wiring, and
channels. `pluto-engine::history::History::resume` owns durable-state
reconciliation. Process task ownership and application paths deliberately stay
in each host; they are lifecycle policy, not engine behavior.

`bootstrap.rs` and `headless.rs` previously duplicated the "config → providers
→ tools → policy → agent → session" wiring. `pluto-engine::runtime` is now the
shared construction path that a future `pluto-acp` frontend should reuse.

- `pluto-engine::runtime::{build, build_headless}` construct both mpsc channels,
  providers, tools, execution policy, specs, resolvers, and `Arc<AgentRunner>`.
  The host retains task spawning and shutdown ownership.
- Application paths remain in each frontend. The CLI chooses its history path
  and owns `Arc<History>`; the backend and state transitions stay private to
  the engine.
- Reuse, do not reimplement: model-switch resolution and context-limit
  selection live in `pluto-engine::runtime`. Theming, CLI argument parsing,
  tracing setup, and everything under `ui/` stay in `pluto-cli`; durable resume
  reconciliation lives in `History::resume`.
- Rewrite `bootstrap::run` and `headless::run_inner` on top of the new builder.
  `headless.rs` keeps its `[runtime]`-only config path while the engine owns its
  non-interactive agent construction; the `pluto.events/v1` schema is pinned by
  `headless_run_writes_public_events_without_secret_or_reasoning` and **must not
  change**.

## Phase 3 — `pluto-acp`

New workspace member, added to `members` in the root `Cargo.toml`. Library only,
no `[[bin]]`. Deps: `pluto-engine` (path), `agent-client-protocol` (pinned),
`tokio`, `serde`/`serde_json`, `tracing`, `anyhow`.

Public surface: one entrypoint, roughly
`pub async fn serve(args: AcpArgs) -> anyhow::Result<()>`, reading stdin /
writing stdout.

Internals:

- **`PlutoAgent`** implementing the SDK's `Agent` trait, holding an
  `EngineConfig`, the resolved `Arc<dyn Agent>` spec, and a
  `HashMap<SessionId, SessionHandle>`.
- **`initialize`** — negotiate protocol version, declare agent capabilities
  (`loadSession: true`, prompt capabilities: text only in v1), record the
  client's capabilities.
- **`session/new`** — take `cwd` as the workspace root, build a session via the
  Phase 2 builder, generate a `session_id` (uuid, as `bootstrap` does today),
  `tokio::spawn(runner.run_loop(&session_id, input_rx))`, and spawn a **forwarder
  task** that drains `event_rx`, emits `session/update` notifications, and
  signals turn termination over a oneshot. `mcpServers` is ignored in v1 —
  respond honestly rather than silently.
- **`session/prompt`** — flatten the text content blocks (error on unsupported
  block kinds), `runner.prompt(text)`, then await the forwarder's turn-terminal
  signal and return the `StopReason`.
- **`session/cancel`** — `runner.cancel()`; the turn resolves via
  `PromptTurnCancelled`.
- **`session/load`** — `History::resume(SessionSelector::Id(session_id))`, replayed as
  `session/update` notifications per spec, then resume. Nearly free: sessions are
  already sqlite-backed and keyed by string id.
- **Permissions** — a `ToolApprover` impl that calls
  `session/request_permission` on the client connection and maps the outcome to
  `ToolDecision`. This is the payoff of Phase 1. Installed via
  `with_approver` at session construction.

Event mapping (`AgentEvent` → `SessionUpdate`) — confirm variant names against
the pinned crate:

| `AgentEvent` | ACP |
| --- | --- |
| `TextChunk` | `agent_message_chunk` |
| `ReasoningChunk` | `agent_thought_chunk` |
| `ToolBatch` | one `tool_call` per entry, status pending |
| `ToolStarted` | `tool_call_update` → in-progress, with args |
| `ToolResult{Ok}` | `tool_call_update` → completed |
| `ToolResult{Err}` | `tool_call_update` → failed |
| `StreamUsage` | `_meta` on an update, or dropped |
| `Notice` | `agent_message_chunk` |
| `PromptTurnComplete` | resolve prompt, `StopReason::EndTurn` |
| `PromptTurnCancelled` | resolve prompt, `StopReason::Cancelled` |
| `TurnLimitExceeded` | resolve prompt, `StopReason::MaxTurnRequests` |
| `Error` | resolve prompt with a JSON-RPC error |

**stdout hygiene is a correctness requirement**: stdout is the JSON-RPC channel.
All tracing goes to `<data_dir>/logs/` (reuse `bootstrap::init_tracing`); a
single stray `println!` corrupts the stream. `headless.rs` prints the final
assembled text to stdout — do not copy that path.

## Phase 4 — `--agent-file` and the `pluto acp` subcommand

- `pluto-engine/src/agent.rs`: `pub fn load_agent_file(path: impl AsRef<Path>) ->
  Result<AgentSpec>` — read + `toml::from_str`, with `thiserror` context naming
  the path. `AgentSpec` already derives `Deserialize` with the right field names
  and defaults, so this is ~10 lines and no new schema.
  - Reserved-name handling: `RESERVED_AGENTS` exists to stop `[[agents]]` in
    config shadowing built-ins. An explicit file is an explicit override, so
    allow any name here and document the divergence in the function's doc
    comment.
  - `pluto-engine` uses `toml = "1.1"` while `pluto-cli` uses `toml = "0.8"`.
    Keep parsing in the engine so `pluto-acp` doesn't pull a third.
- Wire `--agent-file <path>` into all three frontends: it produces the
  `Arc<dyn Agent>` that would otherwise come from `resolve_agent(active, ...)`.
  Touches `pluto-cli/src/config.rs` (hand-rolled arg parsing, alongside
  `resume_arg`/`sessions_arg`), `runtime/bootstrap.rs`, `runtime/headless.rs`
  (replacing its hardcoded `AgentSpec`), and `pluto-acp`.
- `pluto-cli/src/runtime/mod.rs`: add an `acp` arm next to the existing `run`
  arm, delegating to `pluto_acp::serve`. Add `pluto-acp` as a `pluto-cli` dep.
  Graph stays acyclic and one-way: `pluto-cli → pluto-acp → pluto-engine`.
  **`pluto-acp` must never depend on `pluto-cli`** — `pluto-cli` is ratatui,
  crossterm, unicode-width, pulldown-cmark, theming, and ~everything under
  `ui/`, none of which an editor subprocess should link. This is the constraint
  Phase 2 exists to satisfy: anything `pluto-acp` needs from today's
  `bootstrap.rs`/`session.rs` gets promoted into `pluto-engine` rather than
  reached for sideways.
  - Consequence of the single-binary choice: the `pluto` binary still links the
    TUI even when running `pluto acp` — binary size only, no coupling in the
    ACP path. If that ever matters, `pluto-acp` can grow its own `[[bin]]` (or
    a `default-run` split) without touching the layering, since it already
    holds the full entrypoint.
- Docs: `docs/ARCHITECTURE.md` (crate list + the ACP frontend), `docs/TOOLS.md`
  (approval semantics), and a note on `--agent-file`. Per `AGENTS.md`, do not
  leave `ARCHITECTURE.md` asserting the old two-crate layout.

## Verification

**Per phase, in order.**

Phase 1:
- Engine unit tests in `pluto-engine/tests/agent_fsm_test.rs`: a denying approver
  produces `ToolResult{status: Err}` + `ToolFailed`, the tool never executes, and
  the remaining calls in the batch still run. Extend the existing
  `run_loop_integration` wiremock pattern.
- `cargo test -p pluto-cli` and `cargo insta review` for the transcript golden
  changed by `TurnLimitExceeded`.

Phase 2:
- Pure refactor: `cargo test --workspace` green with no golden churn.
- `headless_run_writes_public_events_without_secret_or_reasoning` must pass
  untouched — that is the proof the extraction did not change `pluto run`.

Phase 3:
- `pluto-acp/tests/`: an in-process fake ACP client over duplex streams driving a
  full `initialize → session/new → session/prompt` against a wiremock provider,
  asserting the `session/update` sequence and the returned `StopReason`.
- A permission test: fake client denies, assert the tool did not run and the
  model received the refusal.
- A test asserting nothing but framed JSON-RPC reaches stdout while tracing is
  enabled at `debug`.
- Manual: point Zed at `pluto acp` against a scratch repo; confirm streaming
  text, a tool-call card, a permission prompt, and cancel.

Phase 4:
- Round-trip test: serialise an `AgentSpec`, load it via `load_agent_file`,
  assert equality; plus a bad-file test asserting the path appears in the error.
- `pluto run --agent-file ...` smoke test through the existing headless
  integration test.

**Gates (`AGENTS.md`), before merge:**
- `cargo test -p pluto-cli`; `PROPTEST_CASES=1024 cargo test -p pluto-cli`
- `cargo check --workspace --all-targets`
- `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --check`

**Profiling gate:** `pluto-cli/src/ui/profile.rs`, `ui/bench.rs`, and
`benches/` need no new workload. Phases 1–3 add no user interaction, no render
state, and no allocation on a UI hot path — the approval hook lives in the engine
tool-dispatch task, and `pluto-acp` has no renderer. The one UI-visible change is
rendering `AgentEvent::TurnLimitExceeded`, which replaces an existing
`AgentEvent::Error` render at identical repaint volume. If Phase 2's builder
changes a production API a profiler calls, update the profiler rather than adding
a test-only shim.
