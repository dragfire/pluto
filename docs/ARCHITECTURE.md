# Pluto Architecture

This document describes the system as implemented, verified against source at
the paths cited inline. Where a boundary is planned but not built, it is
labeled explicitly as such — nothing here is aspirational unless marked.

## Component map

```text
┌───────────────────────────────────────────────────────────────────────┐
│ pluto-cli (binary)                                                     │
│                                                                         │
│  runtime/bootstrap.rs   — parses args, loads ~/.pluto/config.toml,     │
│                            chooses host paths and runtime options      │
│  runtime/session.rs     — owns process tasks and shutdown policy      │
│  runtime/event_loop.rs  — interactive frontend: crossterm input,       │
│                            drives ui::UiState, forwards AgentEvent     │
│  runtime/headless.rs    — non-interactive `pluto run`: same engine,    │
│                            JSONL event sink instead of a terminal      │
│  runtime/acp.rs         — `pluto acp` bootstrap: config, catalog,     │
│                            history, and stdio ACP server               │
│  runtime/effects.rs     — UiEffect handlers (runner calls, db, theme)  │
│  runtime/renderer.rs    — frame -> terminal bytes                     │
│                                                                         │
│  ui/ (state.rs, contract.rs, command/, components/, view/,            │
│       frame.rs, screen/, overlay.rs, toolview.rs, profile.rs)          │
│       — reducer-based TUI: UiState::reduce(UiEvent) -> UiEffect.       │
│         Screen composes private owner state; components/ holds the     │
│         region views and behaviors; view/layout.rs composes them.      │
│         Terminal I/O, span encoding, and markdown live in pluto-tui.   │
└──────────────────────────────┬──────────────────────────────────────────┘
                                │ AgentInput::Prompt / CancelRequested
                                │ (mpsc channel)
┌──────────────────────────────▼──────────────────────────────────────────┐
│ pluto-engine (library)                                                 │
│                                                                         │
│  agent/                                                                │
│    AgentRunner::run_loop()                   — single-task actor,      │
│      owns the FSM, consumes AgentInput, spawns background tasks        │
│    transition()                              — pure (AgentState, Input)│
│                                                  -> AgentState function │
│    spawn_llm_task()  — one tokio::spawn per LLM call                   │
│    spawn_tool_task() — one tokio::spawn per tool call in a batch       │
│                                                                         │
│  providers/            — LlmProvider trait + OpenAI-compatible,        │
│                           Google, OpenRouter, LM Studio, OpenCode      │
│                           implementations; SSE stream -> StreamEvent   │
│                                                                         │
│  tools/                                                                │
│    mod.rs      — Tool trait, ToolRegistry (schemas + execute_call)     │
│    context.rs  — ExecutionContext: workspace_root, ExecutionPolicy,    │
│                   read ledger; path confinement lives here             │
│    bash.rs     — BashTool: external runner or approved host shell      │
│    fs/         — ReadFile, WriteFile, EditFile, ListDirectory          │
│    search.rs   — SearchFilesTool                                      │
│    diff.rs     — diff rendering helper for edit_file output            │
│                                                                         │
│  runtime.rs      — builds providers, tools, policy, and runner wiring  │
│  history.rs      — public session/history operations                  │
│  store/          — private trait and SQLite implementation            │
│                    persists messages and AgentState                    │
│                                                                         │
│  config.rs      — EngineConfig (~/.pluto/config.toml): providers,      │
│                    models catalog, tools timeouts, custom agents       │
└─────────────────────────────────────────────────────────────────────────┘
                                │ HTTPS (reqwest)
┌──────────────────────────────▼──────────────────────────────────────────┐
│ External LLM endpoints: OpenRouter, Google Gemini, LM Studio (local),  │
│ OpenCode Zen — all speak either an OpenAI-compatible chat/completions  │
│ SSE format or Gemini's own generateContent SSE format                 │
└─────────────────────────────────────────────────────────────────────────┘
```

`pluto-cli` additionally depends on `pluto-tui`, which sits beside the flow
above rather than inside it: it is the terminal framework, not a stage in the
request path.

`pluto-cli` also depends on `pluto-acp`; the ACP crate depends only on
`pluto-engine` and the pinned `agent-client-protocol` SDK. It does not import
the TUI or any terminal renderer:

```text
pluto-cli --acp subcommand --> pluto-acp --sessions/events--> pluto-engine
       \-- default TUI ------> pluto-engine
```

```text
┌─────────────────────────────────────────────────────────────────────────┐
│ pluto-tui (library) — application-independent terminal framework       │
│                                                                         │
│  view.rs      — ViewContext line accumulator, View, Behavior,          │
│                  FrameBuilder                                           │
│  render.rs    — Span / RenderLine / Region and SGR encoding            │
│  frame.rs     — FrameCompiler: logical frame -> RenderFrame            │
│  driver.rs    — repaint planning against the previous frame            │
│  backend.rs   — crossterm terminal writer                              │
│  term.rs      — VirtualTerminal, the in-process terminal for tests     │
│  markdown.rs  — pulldown-cmark + syntect; feature `markdown`, which    │
│                  is default-off and enabled by pluto-cli               │
│  theme.rs     — Theme, ThemeCatalog, bundled palettes                  │
│  geometry.rs, text.rs, contract.rs — sizing, width/ANSI helpers, the   │
│                  Key and Reducer contracts                              │
│                                                                         │
│  Constraint: this crate names no Pluto application type. Enforced by   │
│  the boundary check in AGENTS.md.                                       │
└─────────────────────────────────────────────────────────────────────────┘
```

See `pluto-tui/ARCHITECTURE.md` for the framework's own pipeline: the
cement/live split, the append-once scrollback watermark, the three repaint
strategies, and the inline viewport geometry. This document does not restate it.

Verified against: `pluto-cli/src/runtime/bootstrap.rs`, `runtime/acp.rs`,
`session.rs`, `event_loop.rs`, `headless.rs`; `pluto-cli/src/ui/mod.rs`;
`pluto-acp/src/lib.rs`, `state.rs`, `session.rs`, `event_map.rs`;
`pluto-engine/src/agent/`;
`providers/mod.rs`; `tools/mod.rs`, `tools/context.rs`, `tools/bash.rs`;
`runtime.rs`, `history.rs`; `config.rs`; `pluto-tui/src/lib.rs`;
`pluto-tui/Cargo.toml` (optional `markdown` feature); `pluto-cli/Cargo.toml`
(crossterm 0.29 via pluto-tui, no rustyline).

## Agent definition and the catalog (verified: `pluto-engine/src/agent/catalog.rs`)

`pluto-engine/src/agent/` separates what an agent *is* from how one *runs*.
`spec.rs` (`Agent`, `AgentSpec`, `ToolFilter`), `catalog.rs`, `markdown.rs`, and
`resolve.rs` are the definition half and are frontend-neutral; `runner/`,
`fsm.rs`, and `protocol.rs` are the runtime half and own channels and tasks.

`AgentCatalog` is built at bootstrap from four sources, in precedence and cycle
order: built-ins (`build`, `plan`), `[[agents]]` in `config.toml`,
`~/.pluto/agents/*.md` sorted by name, then `--agent-file`. The built-in names
are reserved for the first three; only `--agent-file` may shadow one. Two
persistent definitions sharing a name is a hard `DuplicateName` error rather
than a precedence rule.

An agent that pins no `provider` inherits the active model at
`AgentCatalog::resolve` time. That substitution is what makes "which agent" and
"which model" independent axes.

### Live switching

`AgentRunner` holds one `RwLock<Active>` pairing an `AgentSelection { agent,
model }` with the `Arc<dyn Agent>` it resolved to, so the two cannot drift.
`SpecResolver` (built by `bootstrap::spec_resolver` over the agent and model
catalogs) re-derives the spec for any selection, and both `set_model` and
`set_agent` funnel through one private `apply`. The history budget is re-derived
per switch, and the operation budget is snapshotted from the current spec at
each accepted prompt rather than once at boot, so a swapped-in agent runs under
its own limits.

`AgentInput::AgentSwitchRequested` is intercepted at the top of `run_loop`
*before* the FSM and never produces a transition. In `Idle`/`Faulted` it applies
immediately (`AgentSwitchAccepted`); otherwise it is held in `TurnState::pending_agent` and applied at the next `Idle` (`AgentSwitchQueued`, then
`AgentSwitchAccepted`). Deferring keeps one turn under one system prompt and one
tool allowlist. Each provider request declares its attached tool definitions
authoritative over capability claims retained from an earlier agent in durable
history. The queue is actor-owned rather than persisted state, because a
turn-scoped intent stored in `agent_states` would come back to life after an
unrelated restart.

## Agent state machine (verified: `pluto-engine/src/agent/protocol.rs`)

### Operation and steering terminology

An **operation** begins with an idle prompt and ends at completion,
cancellation, fault, or budget exhaustion. A **model request** is one provider
stream within that operation; a **tool batch** is the set of calls returned by
one model request. New protocol names use these terms rather than the ambiguous
"turn".

While an operation is active, frontends may submit up to eight ordered steering
messages (32 KiB total UTF-8 payload). The actor keeps them in process-local
memory while the current model request and its resulting tool batch finish. At
the next model-request boundary it transactionally stores each steer as a
separate user message, acknowledges each id, and starts one request over the
updated history. Steering remains inside the existing operation and therefore
does not reset its budget or apply a deferred agent switch. Undelivered steers
are rejected on cancellation or terminal failure and never replay after a
restart.

The real `AgentState` enum has five variants:

```text
Idle --Prompt--> AwaitingLlm --no calls--> Idle
                    │
                    ├--sandbox-only calls--> ExecutingTools --batch done--┐
                    │                                                     │
                    ├--host-bound calls--> AwaitingApproval --decision--┤
                    │                                                     │
                    └--failure--> Faulted --Prompt------------------------┤
                                                                          ▼
                                                                   AwaitingLlm

`CancelRequested` first stops and joins provider/tool work. The runner then
atomically persists partial output, cancelled results for unresolved calls, a
typed interruption cause, and `Idle`; only after that commit does it emit
`PromptTurnCancelled`. The composer therefore remains locked in `Cancelling` until
the durable history is provider-valid and no cancelled work remains alive.
```

- `Idle` — no turn in progress.
- `AwaitingLlm { phase }` — an LLM stream is in flight (`spawn_llm_task`); `phase` is a data field (`Connecting` / `Streaming` / `Reasoning`), not a separate state (all phases share the same protocol transitions).
- `AwaitingApproval { request_id, calls, approval_reasons }` — the exact tool-call batch is persisted while a frontend asks whether its host-bound calls may run. A stale response with another request id is ignored. The TUI resolves the batch together; ACP resolves each retained call independently, so sibling calls can be allowed, denied, or remembered for the session without changing one another.
- `ExecutingTools { pending }` — one or more tool calls running concurrently; `pending` is the set of call IDs not yet reported back.
- `Faulted(String)` — recoverable failure (network error, unknown provider, a tool call outside the agent's `ToolFilter`). A `Prompt` while `Faulted` starts a fresh turn. Budget exhaustion is deliberately *not* here: an operation that used its allowance did not fail, so it persists its partial work and returns to `Idle` with an `AgentEvent::BudgetExhausted` instead (see `agent::budget`).

There is no generic confirmation state for every tool and no separate `Thinking`/`Finished` state. Approval is deliberately narrower: only a tool declaring `ExecutionRequirement::HostApproval` enters `AwaitingApproval`.

Pure transition logic lives in `transition(state, input) -> state` (`agent/fsm.rs`) and performs no I/O. `AgentRunner::run_loop` receives inputs and delegates control handling, transition planning, budget checks, and task dispatch. `TurnState` owns the live `AgentPhase<ToolTasks>`; only its `ExecutingTools` variant carries the task map. The persisted `AgentState` is an `AgentPhase<HashSet<ToolCallId>>`, projected from the live handles for the transition table and history boundary. Pending IDs are not retained as a second live collection. State variant changes are persisted before their effects; LLM phase changes remain transient.

Provider reloads publish one immutable registry/resolver snapshot under one lock. Resolution retains that snapshot across the callback and provider validation, so callbacks run without a lock and cannot observe mixed generations. Existing requests retain their provider `Arc`.

## Tool dispatch: concurrent `tokio::spawn`, not `futures::join_all`

When `LlmCompleted` carries a non-empty `calls` list, dispatch emits one `AgentEvent::ToolBatch` before spawning each call independently. `ExecutingTools.pending` owns the `HashMap<ToolCallId, AbortOnDropHandle<Result<()>>>`; cancellation aborts and joins those tasks for descendant-process cleanup. Dropping the actor also aborts its owned tasks.


Each `spawn_tool_task` emits `ToolStarted`, calls `ToolRegistry::execute_call` with an unforgeable-in-downstream-crates `ExecutionGrant`, persists the result as a `Role::Tool` message, emits `ToolResult`, and reports `ToolCompleted`/`ToolFailed` back on the input channel. Persistence precedes the result event so cancellation cannot misclassify a completed call. `run_loop` first applies the static `ToolFilter`, then asks each tool for its execution requirement. A batch containing host-bound calls is retained in `AwaitingApproval`; the TUI can resolve it with `ApprovalResolved`, while ACP uses `ApprovalCallResolved` so each exact retained call gets its own grant.

## Delegated child agents

The root agent's `AgentCatalog` is the only selection registry for delegation:
`build` and `plan`, `[[agents]]` entries, sorted `~/.pluto/agents/*.md`
definitions, and the optional command-line `--agent-file`. `delegate.agent`
uses that catalog to build its closed model-facing enum; an unknown name is a
typed tool failure. The root receives five provider-neutral tools:
`delegate`, `subagent_status`, `subagent_send`, `subagent_result`, and
`subagent_cancel`. The child receives its own session, model, budget, and
transcript, but none of those five tools, so delegation has depth one.

`delegate` has three modes. `await` waits for the child's bounded result before
the tool call completes. `spawn` returns the stable child id and lets the root
continue, while the child remains owned by that root prompt operation. Both
operation-owned modes are cancelled and finalized when the prompt operation
ends. `detached` survives that operation boundary and is available only where
the host can show and cancel a selected child; headless fixes its capability to
`await`/`spawn`, and ACP keeps Detached unavailable. A result timeout stops only
the waiter, never the child.

When a Detached child finishes, history leaves one bounded completion notice
pending for the root. Before a later accepted model request, the runner
atomically inserts up to 32 pending notices as system messages and marks each
delivered. A notice contains the stable child id, bounded title, terminal
status, and `subagent_result` retrieval instruction. It never copies the child
report into root history or resumes child work; overflow and unusable rows
remain pending and are reported as progress.

The TUI keeps each child's text, reasoning, tool rows, plan, usage, approval,
status, and restored transcript in a separate bounded view. `Alt+j`/`Alt+k`
select root or child work; `Esc` cancels the selected live child only when its
row is visible, while `Esc` with no child selected keeps its normal root-turn
meaning. `Ctrl+o` inspects the selected child transcript. A child approval is
queued by child id and request id, with root approval taking priority; the
decision is routed to that exact child request. Child output does not replace
the root response or root context occupancy.

The supervisor admits at most four live children. Status pages hold at most 32
rows and 40 KiB, result/cancel requests accept at most 32 ids, and each durable
outcome is capped at 16 KiB. Child event forwarding reserves at most 64
critical events and keeps an 8 KiB volatile text ring. The shared change ledger
tracks at most 1,024 paths written through `write_file` and `edit_file`; repeated
edits collapse to one path entry, and `bash` writes are not observed.
`changed_files` therefore reports tracked paths and shared writers with
truncation and untracked-write flags rather than claiming to be a complete
workspace diff.

The default child factory appends a reporting contract to child system prompts:
`Summary`, `Verification`, and `Unresolved` (or `Remaining work`) sections,
actual check results or `Not run` with a reason, and explicit remaining work.
The root prompt is unchanged. The supervisor extracts the sections the child
provided and keeps its bounded fallback for partial or unstructured output; it
does not invent verification results.

Headless emits events v5. Child records share the root recorder's monotonic
sequence, use the child's session/model in the common envelope, and pair
`subagent_id` with `parent_session_id`. `subagent_spawned` carries the exact
issuing message/call occurrence; `subagent_terminal` carries status, bounded
counts, cumulative token/budget usage, and not the report body. Child tool,
usage, approval, status, message, and cleanup events keep the same child scope.
The headless shutdown drains scoped relay events before writing the root
`terminal`; an inner child completion or notice never ends the root operation.

ACP v1 has no native nested-agent record. Its adapter represents the parent
delegate occurrence and each child run with ordinary tool-call updates, using
`_meta` for the issuing message, parent scope, and stable child id; child
messages, tools, approvals, and notices keep that child scope. ACP enables
operation-owned delegation and host approvals, but keeps Detached unavailable.

## Security posture — read this before assuming isolation

There is no broad `SecurityManager`, permission-profile hierarchy, or workspace-trust mode. The actual gates are:

1. **`ToolFilter`** (`agent/spec.rs`, `pub enum ToolFilter { All, Subset(Vec<String>), None }`) — a static, per-`AgentSpec` allowlist checked once, when the model's tool calls arrive. It answers "may this agent type call this tool at all," not "should this specific invocation be allowed to touch this path/run this command." Calls outside the filter fault the whole turn (`run_loop`'s `LlmCompleted` handling, which turns a disallowed call into `LlmFailed`).
2. **`ExecutionContext` path confinement** (`tools/context.rs`) — real and enforced for every filesystem tool. `resolve_existing` and `resolve_write_target` both canonicalize the target (`std::fs::canonicalize`), reject paths containing `..` components before that, and then require the canonical result to `starts_with(&self.workspace_root)` (`ensure_in_workspace`). All four fs tools route through this: `read.rs:87`, `edit.rs:54`, `list.rs:74` call `resolve_existing`; `write.rs:69` calls `resolve_write_target`. This is genuine sandboxing for filesystem access — it is the one place the old document's confidence was earned.
3. **External sandbox runner** (`tools/bash.rs`, `tools/context.rs`) — `bash` defaults to `execution = "sandboxed"` and sends a versioned JSON request to the configured `[tools.sandbox_runner]` executable. The runner is the isolation boundary and may wrap a container, VM, or platform-native sandbox. Pluto supplies no permissive fallback: a missing runner is an error.
4. **One-call host approval** — `execution = "host"` enters `AwaitingApproval`. The TUI shows the exact arguments and accepts allow-once or deny; ACP presents one exact-call permission request and also supports an explicitly session-scoped grant. Denial becomes a tool error so the model can recover, and sibling calls continue. Headless mode has no trusted human channel and always denies. Host execution still strips provider credentials and enforces timeout/output limits, but otherwise has the user's OS authority.

Net posture: filesystem tools are confined to the workspace; ordinary shell calls cross an externally configured isolation boundary; host shell authority is possible only after an interactive, request-scoped approval. The external runner remains responsible for the strength of its own isolation and cleanup of descendants.

Existing-file writes have an additional revision gate: `write_file` requires
matching `read_file` revision evidence from the current root or child session,
or an explicit matching `expected_sha256`. A child's read ledger is fresh, so
the parent's read does not authorize its overwrite. `write_file` and
`edit_file` serialize with cooperating filesystem-tool writers through the
process-wide path lock. `bash`, editors, and other processes are outside that
lock and are not attributed; an external revision still visible at a digest
check is rejected when it differs from the caller's read or expected revision.
Changes racing after the final stage check and before rename are not guaranteed
to be detected. Existing-file replacements therefore require either a prior
read or a current explicit digest. The rule also covers root writes, because an
ungated parent could erase a child's completed change. Unless the agent already
has that digest, this adds a read request and context for workflows that
previously overwrote without reading. See [the
`edit_file` small-model friction notes](plans/done/EDIT_TOOL_SMALL_MODEL_FRICTION.md)
for related refusal and recovery tradeoffs.

## Data flow: interactive turn (pluto-cli TUI)

```text
 keypress (crossterm)
        │
        ▼
 ui::UiState::reduce(UiEvent) ──▶ UiEffect::SubmitPrompt
        │                              │
        ▼                              ▼
  render (frame.rs/render.rs)   runtime/effects.rs
                                       │
                                       ▼
                          AgentRunner::prompt(text)
                          → AgentInput::Prompt(text) on input_tx
                                       │
                                       ▼
                          run_loop: Idle -> AwaitingLlm
                          spawn_llm_task: loads checkpoint + uncovered history,
                            summarizes when requested, trims only as needed,
                            records sizing, then calls provider.stream
                                       │
                     StreamEvent::{TextChunk,ReasoningChunk,ToolCalls,Done}
                                       │
                          AgentEvent::{TextChunk,ReasoningChunk,...} on event_tx
                                       │
                                       ▼
                          event_loop.rs forwards into ui::UiState
                          → live-region render (Region::Live)
                                       │
                    (no tool calls) ───┴─── (tool calls present)
                          │                          │
                          ▼                          ▼
                 AgentEvent::PromptTurnComplete AgentState: AwaitingLlm -> ExecutingTools
                                             AgentEvent::ToolBatch, then per call:
                                             spawn_tool_task -> ToolRegistry::execute_call
                                             AgentEvent::{ToolStarted,ToolResult}
                                             result saved as Role::Tool message
                                                          │
                                     pending empties: ExecutingTools -> AwaitingLlm
                                             (spawn_llm_task runs again, closing the loop)
```

Verified against `pluto-cli/src/runtime/event_loop.rs`, `pluto-cli/src/runtime/effects.rs`, and the `run_loop`/`spawn_llm_task`/`spawn_tool_task` bodies in `pluto-engine/src/agent/`.

## Data flow: headless (`pluto run`)

`pluto-cli/src/runtime/headless.rs` obtains the same engine runtime through `runtime::build_headless` but replaces the terminal frontend with a JSONL event sink and reads the prompt from a file. Provider, tool, execution-policy, and runner construction remain inside `pluto-engine`. Because headless mode has no authenticated human interaction channel, it records and denies root and child `ApprovalRequested` events rather than silently authorizing host execution. Its delegation capability advertises only operation-owned `await` and `spawn`; Detached is absent from the advertised schema and rejected by both the tool adapter and supervisor host boundary. Event records use `pluto.events/v5`, whose child events retain the shared root sequence while carrying their own session/model and parent scope.

## Request sizing, summarization, and trimming

`spawn_llm_task` (`agent/runner/tasks.rs`) resolves a provenance-aware history
policy before each provider request. Automatic sizing reserves bounded output
and safety headroom, accounts for the system prompt, enabled tool schemas, and
plan text, then converts the remaining input allowance with the fixed
three-bytes-per-token estimator. Explicit `max_history_bytes` remains an
independent history cap. The engine emits `ContextSnapshot` from the exact
assembled request view before fallback trimming; it includes the active
request demand and byte cap, total original durable-history bytes (including
the active tail), budget source,
overhead breakdown, effective token denominator, and active checkpoint
coverage. The UI consumes these values and does not reconstruct engine sizing.

Every mode loads any existing checkpoint with the uncovered message tail;
switching modes does not expand a checkpoint back into archived messages. In
summarize mode, `ModelCompactor` may replace the covered portion of the active
request view with a bounded model-generated summary when the soft threshold is
reached. The summary is an additional `HistoryEntry::Summary`
checkpoint with a `covers_through_id`; inserting it leaves durable messages
untouched. Loading the active view selects the furthest covering checkpoint
(with its row id as a retry tie-break), excludes summary records from the
uncovered tail, and recovers pinned opening prompts from the covered span.
Tool-call groups define safe checkpoint boundaries, and covered call ids are
invalidated in the read ledger. Auxiliary summary usage adds to session spend
but not to main-request occupancy. If summary generation is unavailable,
invalid, ineffective, or fails, the request falls back to history trimming;
cancellation ends the turn before the main provider request. Provider and
validation failures back off until history grows, with a widening gap; only
three consecutive failures of those kinds abandon summarization for the
session. A valid checkpoint that misses the relief threshold resets that
failure streak and becomes eligible again after the base growth gap. Fallback
trimming protects the active checkpoint and pinned prompts as a prefix, so it
can remove only eligible uncovered history.

Trim mode skips the summary request and applies the budget directly. Off
disables future summary requests, the automatic window-derived budget, and
fallback trim; an explicit agent history cap still applies. Trimming can
replace old tool results with a stub or omit old messages. For every elided tool call,
`ExecutionContext::forget_read` removes the call's evidence so the read ledger
(`tools/context.rs`, `ReadLedger`) cannot claim "unchanged since you read it"
for a result the active request no longer contains.

## Persistence

`pluto-engine/src/history.rs` is the public session boundary. The CLI chooses the history path and owns its lifetime, but it cannot name the backend, inspect raw agent state, or perform interruption finalization. `History::resume` resolves the requested session, reconciles stale active work, and returns its typed transcript as one operation. The private `store/` module contains the `sqlx`-backed SQLite implementation. Schema v4 stores `HistoryEntry::Message`, `ToolCancelled`, and `TurnInterrupted` with a typed `InterruptionCause`; context checkpoints are additional summary rows with their covered-through message id, never destructive rewrites. Schema v6 binds each session to the `WorkspaceKey` — a canonicalized directory path — it was born in, first write wins. The store is global to the machine, so `SessionSelector::LatestIn` takes that key and scopes "latest" to one workspace; two checkouts of one project, including a git worktree and the clone it came from, are two workspaces on path alone, and nothing here consults git. Sessions recorded before v6 have no workspace and remain eligible only when the current workspace has none of its own. Resuming a session by id across workspaces stays allowed and is reported through `ResumedSession::workspace`: the process working directory remains authoritative for tools and the system prompt, and the frontend warns rather than relocating the agent. Cancellation finalization is one transaction: it inserts results only for unresolved calls, appends one interruption, and writes `Idle`. ACP uses the same operation for `session/load`: transcript updates are replayed, but no provider or tool work is restarted implicitly.

`pluto-engine/src/runtime.rs` owns live runtime construction. The CLI supplies host-owned choices—workspace, history lifetime, active agent/model, optional context override, and approval mode—as `RuntimeOptions`. The engine constructs provider and tool registries, derives credential exclusions and execution policy, sizes the history budget, builds the switch resolver, and wires channels. `RuntimeParts` returns only the capabilities the host needs for process/task lifecycle. Headless construction follows the same boundary through `HeadlessOptions`; it does not assemble providers, tools, policies, or an `AgentRunner` in the CLI.

## ACP frontend

`pluto acp` serves ACP v1 JSON-RPC over stdin/stdout. `pluto-acp` keeps one
`SessionRuntime` per ACP session, with an independent engine runner, event
forwarder, approval requests, and shutdown join set. `session/prompt` is
supervised outside the ACP dispatch loop so `session/cancel`, permission
responses, and multiple sessions remain live while a provider turn runs.

The event mapping is typed: text and reasoning become message chunks; tool
batches and results become `tool_call`/`tool_call_update`; usage becomes
`usage_update`; notices and budget warnings become visible Pluto message chunks;
budget exhaustion becomes a bounded ACP stop reason; engine failures become
JSON-RPC errors. Tool approval requests carry the exact retained call arguments
and offer allow-once, allow-for-session, and deny. A malformed or unknown
permission choice fails closed.

The implementation advertises durable `session/load`, text prompt blocks, and
file resource links, with no MCP or additional-directory support. Images,
audio, embedded resources, MCP servers, and additional roots are rejected with
`InvalidParams` rather than silently ignored. A file resource link is resolved
against the canonical session `cwd`; when the client advertises
`fs.readTextFile`, Pluto requests the content from the client first so unsaved
editor buffers are visible, then falls back to the workspace file if that
request fails. Other resource URI schemes are rejected. Pluto's built-in tools
still operate directly within the canonical session `cwd`. ACP transcript
resume is supported across processes; in-flight provider/tool work is
reconciled as interrupted and never resumed implicitly.

On boot, persisted `AwaitingLlm`, `AwaitingApproval`, or `ExecutingTools` state is stale because no task survives the old process. Startup reconciles it idempotently with `ProcessEnded` before transcript restoration, restores partial reasoning/content and cancelled tools, and starts the actor in editable `Idle`. It never implicitly restarts provider or tool work. Graceful shutdown uses the same reconciliation path.

## Providers

`pluto-engine/src/providers/mod.rs` defines `LlmProvider` (`stream(history, tools, options) -> TokenStream`) and `build_registry()`, which builds one provider instance per configured endpoint and per merged catalog entry. Implementations: `openai::OpenAiCompatibleProvider` (used for OpenRouter, OpenCode, LM Studio, and any OpenAI-compatible endpoint), and `openrouter` (a thin constructor over it). There is no working Google provider; `[providers.google]` parses only so it can be rejected at the point of use. All speak SSE and parse into the shared `StreamEvent` enum (`TextChunk`, `ReasoningChunk`, `ToolCalls`, `Done{stop_reason, usage}`, `Error`). Credential env vars are read once at registry construction (`OPENROUTER_API_KEY`, `DUMMY_KEY` for LM Studio, `OPENCODE_API_KEY`) and the same variable names are what `credential_environment()` feeds to `ExecutionPolicy::excluded_environment` for `bash` to strip.

A provider instance is bound to one model and carries that model's capabilities — its `ReasoningStyle` and whether it accepts tools. Request construction reads them rather than branching on the provider's name, because the reasoning wire shape is a property of the model, not the endpoint: one endpoint serves models wanting `reasoning: {effort}`, models wanting `reasoning_effort`, and models that reject both.

## UI layer

`pluto-cli/src/ui/` is a reducer-style TUI built on the `pluto-tui` framework, which is itself built directly on `crossterm` (terminal control, key events) — **not** `rustyline`. `UiState::reduce(UiEvent) -> UiEffect` is the single dispatcher; `Screen` composes private owners for the transcript, composer/palette, selection, modals, turn clocks, token and context accounting, statusline, and refresh provenance. The engine's provider-neutral `ContextSnapshot` is the sole source for `/context` sizing details and supplies the full context window used by the status meter; that meter reports latest main-request input tokens against the window, while `/context` alone shows byte demand and the reservation-adjusted budget. Auxiliary summarization usage updates cumulative spend without overwriting main-request occupancy. The live “Summarizing context…” indicator is transient, while success and fallback outcomes are cemented transcript records, including generic markers restored for persisted checkpoints. Component behaviors (`InputBehavior`, `PaletteBehavior` in `components/`) mutate those owners through local APIs or named cross-owner transitions and return `UiEffect`s that `runtime/effects.rs` executes against the runner, database, theme, or process. Rendering is a `Frame` of region-tagged `RenderLine`s (`Cement` / `Live` / `Palette` / `InputChrome` / `InputContent` / `Status`), composed in `pluto-cli/src/ui/view/layout.rs` and turned into terminal bytes by `pluto-tui`'s `render.rs`/`frame.rs`/`backend.rs`. Assistant markdown is rendered by `pluto-tui/src/markdown.rs` (behind the crate's default-off `markdown` feature, which pluto-cli enables), which walks a `pulldown-cmark` pull parser into rows of `Span`s carrying a semantic `Style` that the encoder turns into SGR bytes. `termimad` is **not** used and is not a dependency of any crate in the workspace. `Span::RawAnsi` survives for pre-styled fragments but is no longer how markdown arrives; `pluto-tui/src/markdown.rs` records why that changed. See `pluto-cli/src/ui/ARCHITECTURE.md` for the full rendering pipeline; this document does not restate it.

## Configuration

`pluto-engine/src/config.rs`'s `EngineConfig` (loaded from `~/.pluto/config.toml`) holds: `providers` (per-endpoint base URL/credential config), `models` (a catalog of selectable model entries, each naming a provider and a wire model id), `default_model`, `tools` (`ToolsConfig` — timeouts, output/file size limits), `agents` (user-defined `AgentSpec`s beyond the built-in `build`/`plan`; see also `~/.pluto/agents/*.md`, documented in `docs/AGENTS_AUTHORING.md`), and `log_level`. There is no `profiles`/`overrides` section in this struct — the old document's claim of "profiles, overrides" tools sections does not match the current shape of `EngineConfig`.

Three files live in `~/.pluto`, and only the first is hand-authored:

| File | Owner | Contents |
| --- | --- | --- |
| `config.toml` | the user | providers, catalog overrides, defaults, agents |
| `state.toml` | Pluto | model/agent MRU, last agent per workspace |
| `models.toml` | Pluto | provider discovery cache shared by startup, the TUI, provider setup, and `pluto models sync` |

`models.toml` holds what a provider says it serves — context and output sizes, capabilities, reasoning style, and independent successful-check timestamps — keyed provider → upstream model id. The shared refresh service performs provider discovery, exact models.dev enrichment, retry cooldown, bounded concurrency, and lock-protected read–merge–write updates. `EngineConfig::model_descriptors_with` is the single merge point: discovered entries first, then `[models.*]` overlaid field by field, then each provider's bare model. The picker, the provider registry, and the context meter all read that one map. Both machine-written files are safe to delete; neither is preserved through a `config.toml` write, which is why they are not folded into it — the preference writer is not format-preserving.

### Live catalog publication

The engine's `models` module owns discovery contracts, provider adapters, exact
metadata enrichment, eligibility, cache merging, and `RefreshService`. Adapters
keep their response types private. Runtime endpoint classification and credential
resolution are shared with discovery. Provider failures are independent outcomes;
a valid but incomplete enumeration can add or update rows without authorizing
removals. Models.dev never establishes endpoint availability and cannot supply an
unknown local instance's runtime context limit.

The CLI owns the cache path, refresh tasks, commands, and rendering. Startup and
picker opening request stale checks; explicit refresh bypasses provider freshness.
There is no catalog polling timer. A dedicated lock serializes request reservation
and atomic cache merges, while network requests run outside it. Per-provider
request order rejects older completions, and endpoint generations reject results
from replaced configurations. A failed cache write leaves valid session results
usable.

Publication prepares the runtime registry, resolver, command registry, and picker
from the same catalog before replacing live state. A busy agent defers publication
until its turn finishes, then the event loop repaints the picker. Skipped checks do
not replace pending successful updates. The active selection retains its provider
binding and context budget independently from the published catalog until an
explicit model switch. Refresh neither changes the saved default nor triggers
onboarding. Closing the picker leaves refresh running; quitting aborts its tasks.

## What this document does not claim

Anything not stated above as verified should not be assumed. In particular: there are no remembered approvals, argument-pattern policies, workspace trust levels, bundled container backend, or cross-process resume of an in-flight operation. Approval is allow-once for an exact retained batch, and isolation is only as strong as the configured external runner.
