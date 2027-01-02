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
│                   read ledger, shared background command manager       │
│    bash.rs     — BashTool: foreground shell or background job spawn    │
│    background.rs — BackgroundCommandManager, BashOutputTool,           │
│                   BashKillTool (bash_output / bash_kill)               │
│    fs/         — ReadFile, WriteFile, EditFile, ListDirectory          │
│    search.rs   — SearchFilesTool                                      │
│    diff.rs     — diff rendering helper for edit_file output            │
│    mcp.rs      — the tools of MCP servers                              │
│                                                                         │
│  mcp/            — starts or reaches MCP servers, and ends them        │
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
│ OpenCode Zen, OpenCode Go — all speak either an OpenAI-compatible chat/completions  │
│ SSE format or Gemini's own generateContent SSE format                 │
└─────────────────────────────────────────────────────────────────────────┘
```

`ExecutionContext` owns the session's `BackgroundCommandManager`
(`tools/background.rs`) and exposes it through `background_commands()`. A
child context built by `ExecutionContext::child` clones that manager handle
while replacing `writer_id` with `WriterId::Subagent`, so background jobs are
shared across one runtime rather than scoped to one prompt turn or child.
`build_registry` registers `BashOutputTool` and `BashKillTool` by default next
to `BashTool`; `ToolFilter` implicitly allows both companions in any
`ToolFilter::Subset` containing `"bash"`, and also permits naming either
companion alone.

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
`providers/mod.rs`; `tools/mod.rs`, `tools/context.rs`, `tools/bash.rs`,
`tools/background.rs`; `runtime.rs`, `history.rs`; `config.rs`;
`pluto-tui/src/lib.rs`;
`pluto-tui/Cargo.toml` (optional `markdown` feature); `pluto-cli/Cargo.toml`
(crossterm 0.29 via pluto-tui, no rustyline).

## Agent definition and the catalog (verified: `pluto-engine/src/agent/catalog.rs`)

`pluto-engine/src/agent/` separates what an agent *is* from how one *runs*.
`spec.rs` (`Agent`, `AgentSpec`, `ToolFilter`), `tool_pattern.rs`, `catalog.rs`,
`markdown.rs`, and `resolve.rs` are the definition half and are
frontend-neutral; `runner/`, `fsm.rs`, and `protocol.rs` are the runtime half
and own channels and tasks.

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
- `AwaitingApproval { request_id, calls, approval_reasons }` — the exact tool-call batch is persisted while a frontend asks whether its host-bound calls may run. An answer that names another request, or a request that has closed, is ignored. The TUI resolves the batch together; ACP resolves each retained call independently, so sibling calls can be allowed, denied, or remembered without changing one another. See "Approval: one offer, one check" below.
- `ExecutingTools { pending }` — one or more tool calls running concurrently; `pending` is the set of call IDs not yet reported back.
- `Faulted(String)` — recoverable failure (network error, unknown provider, a tool call outside the agent's `ToolFilter`). A `Prompt` while `Faulted` starts a fresh turn. Budget exhaustion is deliberately *not* here: an operation that used its allowance did not fail, so it persists its partial work and returns to `Idle` with an `AgentEvent::BudgetExhausted` instead (see `agent::budget`).

There is no generic confirmation state for every tool and no separate `Thinking`/`Finished` state. Approval is deliberately narrower: only a call whose `ExecutionRequirement` is `HostApproval` or `ExternalFilesystem` enters `AwaitingApproval`.

Pure transition logic lives in `transition(state, input) -> state` (`agent/fsm.rs`) and performs no I/O. `AgentRunner::run_loop` receives inputs and delegates control handling, transition planning, budget checks, and task dispatch. `TurnState` owns the live `AgentPhase<ToolTasks>`; only its `ExecutingTools` variant carries the task map. The persisted `AgentState` is an `AgentPhase<HashSet<ToolCallId>>`, projected from the live handles for the transition table and history boundary. Pending IDs are not retained as a second live collection. State variant changes are persisted before their effects; LLM phase changes remain transient.

Provider reloads publish one immutable registry/resolver snapshot under one lock. Resolution retains that snapshot across the callback and provider validation, so callbacks run without a lock and cannot observe mixed generations. Existing requests retain their provider `Arc`.

## Tool dispatch: concurrent `tokio::spawn`, not `futures::join_all`

When `LlmCompleted` carries a non-empty `calls` list, dispatch emits one
`AgentEvent::ToolBatch` before spawning each call independently.
`ExecutingTools.pending` owns the
`HashMap<ToolCallId, AbortOnDropHandle<Result<()>>>`; cancellation aborts and
joins those tasks for descendant-process cleanup. Dropping the actor also
aborts its owned tasks. Those handles belong to prompt-turn tool calls; a
background shell job spawned by one of those calls is owned by the session's
`BackgroundCommandManager` instead of `TurnState` (see below).


Each `spawn_tool_task` emits `ToolStarted`, calls `ToolRegistry::execute_call` with an unforgeable-in-downstream-crates `ExecutionGrant`, persists the result as a `Role::Tool` message, emits `ToolResult`, and reports `ToolCompleted`/`ToolFailed` back on the input channel. Persistence precedes the result event so cancellation cannot misclassify a completed call. `run_loop` first applies the static `ToolFilter`, then asks each tool for its execution requirement. A batch containing host-bound calls is retained in `AwaitingApproval`; the TUI can resolve it with `ApprovalResolved`, while ACP uses `ApprovalCallResolved` so each exact retained call gets its own grant.

### Approval: one offer, one check

```text
ApprovalReason ──> ApprovalOffer ──> ApprovalCall ──> TUI / ACP menu
 (policy)           (choices)         (the event)          │ answer
                                                           ▼
ExecutionGrant <── execution_grant_for_call <── CheckedAnswers <── PendingApproval
      │                                              │
      ▼                                              └──> PermissionRule (reuse)
ToolRegistry (works out what the call needs again; the grant must be for exactly that)
```

`ApprovalReason` holds the policy, in two exhaustive methods:

| Reason | Needs the user's own answer | May found a rule | Choices offered |
|---|---|---|---|
| `ExplicitHostRequest`, `SandboxUnavailable`, `ExternalNetworkRequest` | no | yes | once, session, workspace, deny |
| `McpToolCall` | no | no | once, deny |
| `ExternalFileRead`, `ExternalFileWrite` | yes | no | once, deny |

Every tool of an MCP server returns `McpToolCall`; see "MCP servers and their
tools" below. The external file reasons are described in "External file requests".

- `ApprovalOffer` (`agent/approval.rs`) is built from what the call needs and
  travels on each `ApprovalCall`. The reason alone gives the choices above. An
  external read adds "session" if its request carries a scope and the frontend
  declared `ReadScopeDisplay::Shown`, as the TUI and ACP do. Frontends MUST
  build their menus from the offer. One answer for
  several calls may be only a choice that all of them offer
  (`ApprovalOffer::common`). If one of the calls is an `McpToolCall`, that is
  only "deny": such a call is allowed by an answer of its own.
- `PendingApproval` (`agent/runner/approval.rs`) is the open request. Batch,
  per-call, and child answers, and a child withdrawal, all go through it before
  the state machine sees them.
- `CheckedAnswers` is its only output. Dispatch and rule founding accept nothing
  else, and no other module can build one.

| Answer | Result |
|---|---|
| A choice the call was not offered | that call is refused with a tool error; the turn continues |
| Child answers that do not name each waiting call exactly once | every call of that request is refused; the child continues |
| Another request, an unknown call, a second answer, no open request | ignored with a warning; an open prompt keeps waiting |

A request is identified by its `issuing_message_id` and `request_id`, because
providers may reuse a call id in a later response. The first answer for a call
is final.

`--yolo` and `approval = "auto_approve"` never answer for a reason that needs
the user's own answer. Headless mode denies every request.

A session paused at an approval stores the reason. A Pluto that does not know a
stored reason refuses to load that session and changes nothing in it.

A host grant carries the reason the user saw. If the call needs approval for
another reason when it runs, or no longer needs any, the registry refuses it.

### External file requests

This path runs only in `ExternalAccessMode::ScopedApprovalInteractive`. In
`RejectOutsideConfiguredRoots` a tool asks for nothing and refuses the path
itself. `ExternalAccessInputs::select` (`access.rs`) is the only place that
chooses, once per runtime:

| Runtime | `ApprovalPrompts` | Mode |
|---|---|---|
| TUI, also after `/resume` and a plan handoff | `Interactive`, scope shown | scoped, if `access.enabled_external_approvals` |
| ACP session, new or loaded | `Interactive`, scope shown | scoped, if `access.enabled_external_approvals` |
| Either one with no provider client (`--mock`) | any | rejecting |
| `pluto run` (`build_headless`) | cannot be declared | rejecting |
| A builder that declares nothing | `Unavailable`, the default | rejecting |

`--yolo` and `approval = "auto_approve"` are not inputs. The mode lives in the
`ExecutionContext`: children inherit it, a model or agent switch keeps it, and
the model's instructions are written from it.

```text
read_file, list_directory, search_files, edit_file, write_file
      │ execution_requirement ──> external_requirement (tools/external.rs)
      ▼
ExternalFilesystemRequest { operation, targets, scope }
      │ moved into                         │ covered by a session read scope:
      ▼                                    │ nobody is asked
PendingApproval ── copy for display ──> ApprovalCall::external_files
      │ moved out by a checked allow answer
      ▼
ExecutionGrant ──> ToolRegistry builds the request again; the two must be equal
      │ into_file_authority
      ▼
FileAuthority (tools/reach.rs) ──> ReadTarget, or TargetPath + TargetBoundary
      │ the only types the file workers accept
      ▼
the same workers as for workspace files
```

- A request is data, not authority. It is not `Clone`, has no serialization,
  and holds plain paths, which the file workers do not accept.
- It lists every external path of the call in argument order, repeats included,
  each with its argument, the text the model wrote, and the canonical path. A
  file that does not exist yet has its canonical parent and its name. Paths
  that need no approval are not listed; the argument tells which ones are.
- Each target also holds the identity of what was found there: device, inode,
  and creation time, or those of the nearest existing directory for a new file.
  Another file at the same path is therefore another request.
- Reads are external outside the read roots. Writes are external outside the
  workspace, so a write to an extra read root is external too.
- Bad arguments, `..`, a path that cannot be resolved, and a protected path are
  errors for the model and never a prompt. A protected directory is also
  recognized under another name for the same directory.
- The request lives in `turn.approval`. Leaving the approval phase drops it, and
  dispatch drops what no allow answer took. The stored `AwaitingApproval` state
  has the call and its reason only, so a resumed session cannot approve it.

| Grant | Call needs nothing | Call needs host approval | Call needs external files |
|---|---|---|---|
| sandboxed | runs | refused | runs if session read scopes cover every target now |
| host, for a reason | refused | runs if the reason is the same | refused |
| external files | refused | refused | runs if the requests are equal |
| denied, or answer rejected | refused | refused | refused |

Building a request opens no file and creates nothing, but it looks up metadata,
which never returns on a dead mount. In this mode every requirement is looked up
on a thread of its own (`tools/lookup.rs`): by the model task before it reports
the calls, and by the tool task before a call runs. The actor only reads the
answer (`PlannedRequirements`), and a cancel abandons the lookup at once. A
session and its children share 8 such threads. If all of them are stuck, a call
waits 5 seconds and then fails.

**Reaching the file.** An external path is walked from `/` through open
directories without following a link (`pinned.rs`), and what was opened is
compared with the identity in the grant. A swapped link, file, or folder is
refused, and a FIFO or device is never waited for. Files outside the workspace
cannot be reached this way on platforms other than Unix.

**Writes.** `TargetBoundary::ExternalFile` names the one approved file. The
temporary file is created, checked, and renamed inside the open directory. The
identity and the expected content are checked again right before the rename. A
file approved as new is never replaced, also if it appears at the last moment.
Missing parents are created one name at a time, only those the path names. All
files of an `edit_file` call are planned and staged before the first rename. If
a later rename is refused, the earlier ones stay and the error names them. One
gap remains: a file that another process puts at an existing target between the
last check and the rename is replaced.

**Folders.** Approval of a folder read covers everything below it for that call.
The walk (`tools/walk.rs`) follows no link. It leaves out protected roots and the
credential paths that the `bash` sandbox hides, also under another name, and the
result says that something may be missing. Approval of a credential path
by its own name covers it. Without a known home directory these paths are
unknown, so no external folder can be read. Ignore files above the approved
folder are not read.

**Session read scopes.** `ExternalReadGrant` is one file or one folder with
everything below it. The scope is the one in the approved request, which the
user saw. It lives in the `ExecutionContext`, is shared with child agents, and
is never stored or shown to the model. It never covers a write, a protected
path, or a credential path. None is offered for a credential path, `/`, the home
directory, or a folder above it.

| Call | Scope it can offer |
|---|---|
| `read_file` | that file |
| `list_directory`, `search_files` on a folder | that folder and everything below it |
| `search_files` on a file | that file |
| `edit_file`, `write_file` | none |

**What the user sees.** `ExternalFilesView` is a copy of the request for
display: the action, each target, and the session scope. The engine writes the
sentences about them (`agent/approval_text.rs`), so the TUI and ACP say the
same. `visible.rs` makes text from the model safe to show: control characters,
bidirectional overrides, invisible characters, and right-to-left letters are
escaped, and a path with a space or a quote is quoted. A note under the path
names its other non-ASCII characters.

- TUI (`ui/components/external_approval.rs`): used if any call of the request is
  for external files or an MCP tool. The layout gives it a row budget. It fits
  itself to that budget by leaving out arguments first and paths last, it always
  keeps the choices, and it says what is missing.
- ACP (`pluto-acp/src/external_files.rs`): the protocol defines the title and
  the option names as text for the user, so the action, the paths, and the
  coverage of each option are in those. The content and the locations repeat
  them.

A frontend MUST NOT declare `ReadScopeDisplay::Shown` unless the user sees the
scope next to the session choice.

**Ledgers.** Read evidence, `/diff`, and trimming use the canonical path, and
results show it in full. A result for an external file attaches no nested
`AGENTS.md`.

### MCP servers and their tools

```text
config.toml [mcp] ─────┐
                       ├─> McpRuntimeInput ─> McpRuntime::start ─> McpRuntime
.mcp.json + approval ──┤    (host, admission)     (runtime.rs)       │
ACP client servers ────┘                                              │
                                                                       ▼
ToolRegistry <── tools::mcp::register <── name_tools (fixed order, no name twice)
```

- `mcp/` holds the configuration, the processes, and the client. Only
  `mcp/rmcp_client.rs` may name the `rmcp` crate, and `cargo xtask` checks that.
  The rest of Pluto sees `McpConnection`.
- There are two transports: a child process over pipes (`mcp/process.rs`), and
  Streamable HTTP (`mcp/http.rs`: header values, known secrets, the HTTP client
  and its redirects). Both use the same start, status, limits, and shutdown.
- Over HTTP, `mcp/rmcp_client.rs` puts its own `HttpClient` around the one of the
  library. It drops response bodies from errors, notes whether a request could
  connect and whether the server has forgotten the session, and refuses the
  stream on which a server sends by itself. Only the forgotten session closes the
  connection. The library MUST NOT set up a new session after a 404: it would
  send the failed message again.
- Configuration readers make `ValueSource` references. What an ACP client sends
  comes in as `McpLiteralServer` and MUST stay literal. It belongs to one session
  and MUST NOT be stored on the shared `AcpServeOptions`.
- `tools/mcp.rs` makes a `Tool` of each listed tool. Its origin is the namespace
  of the server, so the filter, approval planner, and dispatcher use the real
  exposed name in both loading modes.
- `McpToolLoading` is the config choice. Registration resolves it once to a
  `McpToolLoadingDecision`; `auto` selects on-demand when the combined MCP
  definition bytes exceed 10% of the context window. On demand, the registry holds
  the two helpers, and a child gets them with the other tools its filter admits.
- `direct` keeps MCP definitions in each request. In on-demand mode, the
  filtered view leaves MCP definitions out of `tools` and offers the fixed
  `find_mcp_tools` and `call_mcp_tool` helpers only when the agent's filter
  admits a registered MCP tool. The system message contains only admitted
  server and tool names plus the helper instructions. Server descriptions and
  schemas arrive only in marked search results and schema errors.
- A valid `call_mcp_tool` call is rewritten to the real MCP name and arguments
  as completed calls arrive, before validation, requirement planning, approval,
  or assistant-turn persistence. This keeps all MCP calls on the ordinary
  filter, approval, event, history, and dispatch path. Invalid helper targets
  return a tool failure and never dispatch another tool.
- The host reads the workspace-root `.mcp.json` once per session. The engine
  admits an entry only when its name and versioned fingerprint match an
  approval. The fingerprint covers the configured command, arguments, values,
  URL, enabled tools, and timeouts. It does not cover the contents of a file
  that the command runs.
- Project variable names enter the environment filter only after approval.
  Unapproved entries appear in capability reports and `/mcp`, and cannot start
  or connect. The host builds `McpRuntimeInput`, and `runtime.rs` starts its
  servers before it builds the runner. The set of tools does not change until
  the next build.
- The host owns `RuntimeParts::mcp` and shuts it down with the session. A child
  shares the tools and never starts or ends a server.
- `AgentRunner::room_for_more_tools` bounds direct definitions and the names
  and fixed helper overhead used on demand, so MCP cannot make a model window
  too small for the session. A name that does not fit is reported as `NoRoom`.
- Failures travel in `CapabilityReport::mcp`, beside those of skills and
  instructions. `/mcp` shows `McpRuntime::status` and says when
  `McpRuntime::tool_loading_decision` is on demand.

What a server sends is not trusted. Its hints about a tool are not read. Its text
reaches the model only inside `<untrusted_external_content>`, and the user only in
visible characters. `is_library_log` marks the log events of `rmcp`, which can
quote a server; every host that writes a log MUST drop them.

A call is approved alone:

| Frontend | A request with several calls |
|---|---|
| TUI | the calls that one answer may cover come first, then each MCP call as a step of its own (`ui/modal/approval.rs`) |
| ACP | one permission request for each call, as for every tool |
| `pluto run` | every call is denied, unless approval is automatic |

### Background shell jobs: session-runtime ownership

`bash` with `run_in_background: true` spawns through the session's
`BackgroundCommandManager` and returns `ToolStatus::Ok` JSON containing
`task_id`, `status: "running"`, and `mode: "background"`. It builds the child
command with the same `prepare_shell_command` helper, sandbox/host selection,
`execution` modes, command-keyed `grant_key`, and approval policy as foreground
`bash`. `execution_requirement` validates `run_in_background` and
`timeout_secs` (`1..=2_592_000`, optional and only valid with
`run_in_background: true`) before any host approval prompt. External-runner
background jobs receive the unchanged `pluto.external-runner/v1` JSON on
stdin, followed by stdin close; `command_timeout` bounds only that stdin
handshake, and a handshake timeout or write failure ends the job as `failed`.

Ownership and process supervision are split along these boundaries:

- **Runtime ownership, not `TurnState`.** Jobs live in the manager's map,
  never in `TurnState`'s task map or `ExecutingTools.pending`. `turn.halt` on
  `CancelRequested` (`Esc`), normal turn completion to `Idle`, turn faults,
  and budget stops therefore neither kill background jobs nor wait on them.
  A spawning subagent finishing or being cancelled also leaves its jobs
  running: `ExecutionContext::child` shares the root manager, and each job
  records its creator's `WriterId` as `owner` (`"root"` for root jobs or the
  subagent ID for child jobs). Jobs are visible session-wide within that
  runtime and never reattach after a process restart or crash. They stop only
  on `bash_kill`, per-call `timeout_secs` (`timed_out`), session/runtime
  shutdown, or an infrastructure failure (`failed`).
- **Admission and capacity.** `spawn` rejects jobs once admission is closed
  and refuses a 9th active (`running` or `cancelling`) job with the active
  count and active task IDs; it never evicts an active job. Unpinned terminal
  retention targets 32 jobs, each stream keeps a 256 KiB byte ring, and the
  process is spawned with `kill_on_drop(true)` and `process_group(0)` on Unix.
  Steady state is about 40 job records (~20 MiB of ring buffers); pinned
  completion batches can transiently raise that to 72 records (~36 MiB worst
  case).
- **One signalling authority per job.** `GroupController` is the sole owner
  of Unix process-group signals (`-pgid`) and serializes them on a mutex with
  phase `Running`, `Terminating`, `FinalKilled`, or `Disarmed`. A first graceful
  kill moves `Running` to `Terminating` and sends one `SIGTERM`; later graceful
  calls neither signal again nor extend the fixed 3-second grace timer held in
  the worker's select loop. `kill_final` transitions once to `FinalKilled` and
  sends at most one group `SIGKILL` (for `force: true`, timeout, failure,
  shutdown, or grace expiry). Clean leader exit disarms cleanly when readers
  reach pipe EOF (`disarm_clean`), preventing any signal to an empty or reused
  PGID; if readers do not drain within the post-exit drain window, descendants
  still hold pipes open and `kill_final` runs. `WorkerGroupToken::drop`
  SIGKILLs a group still `Running` or `Terminating` when a worker is dropped,
  and the worker owns `Child` with `kill_on_drop`. On non-Unix platforms group
  signalling is compiled out and termination uses child `start_kill`, giving
  weaker descendant-tree cleanup.
- **Worker-independent escalation.** Grace and kill escalation timers live in
  the session manager's job worker future (`tracker.spawn`), not in the
  `bash_kill` tool future. `bash_kill` only sends a kill-mode `watch` update
  and then waits on job state for up to 10 seconds. Cancelling the `bash_kill`
  call or pressing `Esc` during it therefore never cancels SIGTERM-to-SIGKILL
  escalation. `bash_kill` and `bash_output` declare
  `ExecutionRequirement::Sandboxed` and `WriteCapability::ReadOnly`, never
  spawn a process themselves, and accept only `bg_...` IDs, never OS PIDs.
- **Pre-first-poll `JobExitGuard`.** `spawn` inserts the `JobShared` record and
  constructs `JobExitGuard` synchronously before `tracker.spawn(future)`, then
  moves the guard into the future (held as `_exit_guard`). If the worker task
  is aborted or dropped before its first poll, Rust still drops the guard. Its
  `Drop` records a nonterminal job as `failed` when admission is open (or
  `killed` once closed), sets bounded detail, marks a notice pending when
  admission is open, and bumps the `watch` revision. Because `is_active`
  derives from status, this frees an active-job slot immediately and wakes
  waiters even though the worker body never ran.
- **Byte rings, raw cursors, and `watch` waits.** Each `ByteRing` tracks an
  absolute `start` offset (advanced on overwrite) and `end` offset. Slices
  compute `next_*_offset = *_start_offset + raw_bytes_returned` before lossy
  UTF-8 conversion, and `build_output_json` binary-searches the raw slice size
  so the serialized flat JSON envelope fits `max_output_bytes`. Stream fields
  (`stdout`, `stderr`, `*_start_offset`, `next_*_offset`, etc.) are flat
  top-level fields, never nested stream objects. `bash_output` subscribes to
  the job's `watch` revision channel while holding the state lock and marks
  the current revision seen before taking its `(stdout.end(), stderr.end())`
  baseline, so output arriving between baseline and subscribe cannot be
  missed. It wakes on terminal status or stream ends exceeding the baseline;
  terminal jobs and explicit offsets with unread bytes skip the wait. A wait
  deadline produces `wait_timed_out: true` with a normal snapshot.

#### Model completion notices and user progress

Terminal transitions set `notice_pending` (with a monotonic `finished_seq`)
only while admission is open. Completion handling separates the user-facing
event from durable model context:

- **Non-blocking user `Progress`.** `after_job_terminal` emits
  `AgentEvent::Progress` for the user — never `Notice` or `ToolResult`. The
  manager calls one observer installed on the root runtime's event sender
  (`install_background_observer` in `runtime.rs`), using non-blocking
  `try_send`: `Full` logs a warning and drops that progress event (never
  blocking the job worker or delaying cleanup), and `Closed` logs at debug.
  Child contexts clone the manager and do not install a second observer.
- **Root-only durable `Role::System` notices.** Only the root actor
  (`one_run.is_none()`) calls `deliver_background_command_notices` and
  persists notices, before `record_prompt` on a fresh prompt accepted from
  `Idle`/`Faulted` and at `starting_llm` boundaries for `!input_is_prompt`
  (between tool batches before the next model request). `prepare_notice_batch`
  selects pending jobs in finish order, pins them with `notice_pinned`, and
  caps a batch at `MAX_NOTICE_BATCH` (32). Both `notice_pinned` and
  `notice_pending` jobs are exempt from `evict_terminal_locked`, which evicts
  oldest-finished unpinned non-pending terminal jobs beyond the retention target
  of 32. Spawn admission caps unpinned `notice_pending` terminal jobs at 64 so a
  child agent cannot grow an undelivered backlog without bound while root waits
  on it (at most 8 already-active jobs can still finish concurrently). Together
  with the 32-job pinned batch and 8 active slots, record count and ring memory
  stay bounded, and a notice never names an ID evicted before persistence. Model notice text contains the `task_id`, engine
  status/exit code, and a `bash_output` retrieval instruction — never command
  text (the user `Progress` string separately includes a bounded preview).
- **Transactional batch and retry.** All selected notices persist in one
  `save_messages` transaction. On success `complete_notice_batch(..., true)`
  clears `notice_pending` (when `finished_seq` still matches), clears
  `notice_pinned`, and applies retention eviction. On store error
  `complete_notice_batch(..., false)` unpins the jobs and logs a warning while
  leaving `notice_pending` set for a later model boundary; persistence
  failure does not fault the turn. Delivery never auto-starts a model turn
  while `Idle`: notices wait for an already-started prompt or a live turn
  boundary. Single-task `bash_output` or `bash_kill` observing terminal state
  clears `notice_pending`; list-mode `bash_output` does not.

- **TUI background process view.** `BackgroundCommandManager::ui_snapshot` is
  read-only (`map -> state` lock order, never `get_job` or `clear_notice_for`):
  viewing jobs never consumes `notice_pending` or triggers eviction. Each job
  keeps a bounded `LineTail` (200 completed lines of <=512 bytes plus two 1024-byte
  partial buffers, with fixed start-of-line timestamps so unchanged snapshots
  compare equal) and a control-stripped command string up to 8 KiB. Stopping from
  the UI calls `request_kill_for_ui`, which only sends `KillMode` on the worker's
  `kill_tx` watch channel—never direct `GroupController` signals. The overlay
  (`OverlayState::BackgroundJobs`, one modal with internal List/Detail mode)
  renders into volatile `Region::Palette` rows bounded by `render_limited`; the
  docked indicator row lives inside the budgeted `band` so it yields before the
  composer. Effects read snapshots and send `UiCommand::BackgroundJobsSnapshot`
  tagged with `session_id` back over `control`. Periodic refreshes compute and
  send inline on the effect task (so concurrent tasks cannot reorder snapshots)
  and drop on `Full`, since each snapshot is complete state and the next tick
  fetches a fresh one.

#### Host shutdown ordering and frontend progress rendering

Closing admission (`close_admission`) marks `admission_closed`, clears the
atomic `admission_open` flag, closes the manager's `TaskTracker`, cancels its
`shutdown_token`, clears pending notices, and sends force-kill on every job's
`kill_tx`. `drain_within` closes admission and waits on the tracker up to a
deadline, then aborts remaining worker handles and waits one further bounded
interval, returning `BackgroundDrain::Settled` or `StillRunning`. The root
`AgentRunner::run_loop` also installs a `RootBackgroundGuard` RAII value (for
`one_run.is_none()`) whose `Drop` closes admission if the actor future returns
early, errors, or is aborted, and `ShutdownRequested` closes admission
explicitly before finalizing the operation and calling `turn.halt`. Hosts do
not rely on the actor alone:

| Host shutdown path | Background command ordering |
|---|---|
| `RuntimeSession::shutdown` (`runtime/session.rs`) | Calls `close_admission()` first, before child and actor shutdown and task joins; later drains workers into `ShutdownReport.background`. `all_clean()` requires `background == BackgroundDrain::Settled` alongside the other clean checks |
| Headless `shutdown_actor` (`runtime/headless.rs`) | Closes admission before subagent shutdown and actor shutdown/join, then calls `drain_within` before `pluto run` exits, logging if still running |
| ACP `Session::shutdown` (`pluto-acp/src/session.rs`, `SessionRuntime::shutdown`) | Closes admission before cancelling its shutdown token, cancelling permissions, and failing active turns, then calls `drain_within` after joining the engine task |
| `ManagerInner::drop` | Last-resort close: closes admission/tracker, cancels token, kills process groups with `kill_final`, and aborts worker handles |

Because headless exit kills remaining jobs, a headless model that needs
background output MUST read or wait for it before finishing. Neither Pluto
restart nor crash recovery reattaches to old jobs; persisted session history
only retains any completion notices already saved.

Frontends treat `AgentEvent::Progress` as non-terminal:

- **TUI.** `on_progress` in `pluto-cli/src/ui/screen/agent.rs` calls
  `transcript.cement_progress_notice(message)` rather than `cement_terminal`.
  That method appends a nonterminal notice beside `live` without settling the
  live region, touching `live` itself, open rails, or reasoning clocks. If
  `live` is Markdown with a safe paragraph boundary it cements only that safe
  prefix first so the notice lands below preceding paragraphs; if there is no
  safe boundary (an open fence, table, or unbroken paragraph) it inserts no
  notice rather than splitting the block or reordering text. Neither
  `on_progress` nor `cement_progress_notice` calls `end_turn_dispatch` or
  `turn.finish_turn`, so a completion `Progress` event while Idle or mid-turn
  never ends the turn or hands the composer back mid-stream.
- **ACP.** `send_fresh_progress_notice` maps `Progress` to a nonterminal
  `AgentMessageChunk` with a fresh `fresh_message_id()` (distinct from
  `assistant_message_id` and without mutating it), so clients never merge the
  notice into model output, and it never calls `end_turn`, leaving the active
  prompt slot open.

## Delegated child agents

The root agent's `AgentCatalog` is the only selection registry for delegation:
`build` and `plan`, `[[agents]]` entries, sorted `~/.pluto/agents/*.md`
definitions, and the optional command-line `--agent-file`. `delegate.agent`
uses that catalog to build its closed model-facing enum; an unknown name is a
typed tool failure. The root receives five provider-neutral tools:
`delegate`, `subagent_status`, `subagent_send`, `subagent_result`, and
`subagent_cancel`. The child receives its own session, model, budget, and
transcript, but none of those five tools, so delegation has depth one.

`delegate` returns the stable child ID and lets the root continue. The
current prompt operation owns the child and waits for it before completing
normally. Cancelling the operation cancels its children. A result timeout
stops the waiter while the child keeps running. History retains `await` and
`detached` for existing child records and receipts.

Continuing a finished child starts a new operation-owned run in the same
child session. The child reads the existing conversation. Each run has
its own ID, parent occurrence, outcome, and completion notice. The store
admits one active run per child session.

History stores bounded completion notices for spawned children and retains
pending notices from older detached children. Before an accepted model
request, the runner atomically inserts up to 32 pending notices as system
messages and marks each delivered. Each notice contains the child ID,
bounded title, terminal status, and `subagent_result` retrieval instruction.
Overflow and unusable rows remain pending and are reported as progress.

The TUI keeps each child's text, reasoning, tool rows, plan, usage, approval,
status, and restored transcript in a separate bounded view. `Alt+a` opens a
list of child conversations and targets the selected conversation's latest
run for live messaging or cancellation. `Alt+j`/`Alt+k`
select root or child work. `Esc` cancels the selected live child when its row
is visible. If a live child is selected but its row is not visible, `Esc` does
nothing. If no child is selected or the selected child has finished, `Esc`
cancels the busy root turn. `Ctrl+o` inspects the selected child transcript. A
child approval is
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

Headless emits events v6. Child records share the root recorder's monotonic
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
operation-owned delegation and host approvals.

## Security posture — read this before assuming isolation

There is no broad `SecurityManager`, permission-profile hierarchy, or workspace-trust mode. The actual gates are:

1. **`ToolFilter`** (`agent/spec.rs`, `pub enum ToolFilter { All, Subset(Vec<ToolPattern>), None }`) — a static, per-`AgentSpec` allowlist checked once, when the model's tool calls arrive. A `ToolPattern` is an exact exposed name, or `mcp__<namespace>__*`, which matches tools whose `Tool::origin` is that namespace and never looks at the name. `ToolFilter::admits` is the one predicate; `FilteredToolView`, dispatch validation, and `child_tools` all use it. The namespace of an MCP tool is its server. It answers "may this agent type call this tool at all," not "should this specific invocation be allowed to touch this path/run this command." Calls outside the filter fault the whole turn (`run_loop`'s `LlmCompleted` handling, which turns a disallowed call into `LlmFailed`).
2. **Path confinement** (`tools/context.rs`, `tools/reach.rs`) — enforced for
   every filesystem tool. A tool gets the files it acts on from the
   `FileAuthority` of its grant, never from its arguments alone. Without an
   external grant, which only the user's own answer gives, a path with `..` is
   refused, the rest is canonicalized, and the result must lie in the workspace
   or, for a read, in a configured read root or an approved session read scope. A
   protected root is refused under every name for it, such as a macOS firmlink or
   a bind mount.
3. **Shell sandbox selection** (`tools/bash.rs`, `tools/sandbox.rs`,
   `tools/context.rs`) — `bash` defaults to `execution = "sandboxed"`. A
   configured `[tools.sandbox_runner]` external runner wins and receives a
   versioned JSON request; otherwise Pluto uses a probed platform sandbox
   (Seatbelt `sandbox-exec` on macOS, Bubblewrap `bwrap` on Linux) when
   available. With no available backend or `sandbox = "off"`, `sandboxed`
   becomes `HostApproval(SandboxUnavailable)`: it never silently falls back
   to unapproved host execution. Background `bash` uses the same policy and
   grant key.
4. **Host approval and non-approving companions** — `execution = "host"` (and
   unavailable-sandbox calls) enters `AwaitingApproval`. The TUI shows the
   exact arguments of the batch and takes one answer for it, except that each
   call of an MCP tool gets its own; ACP presents one
   permission request per exact call. Both show the choices the engine offers.
   Denial becomes a tool error so the model can recover, and sibling calls
   continue. Headless mode has no trusted human channel and always denies
   host-bound calls. Host execution still strips provider credentials and,
   for foreground calls, enforces command timeout/output limits, but
   otherwise has the user's OS authority. `bash_output` and `bash_kill`
   declare `ExecutionRequirement::Sandboxed`, never spawn processes, and
   never request host approval.

An MCP server is a program with the user's own rights, or a service at a URL.
None of these gates confines it. Approval covers the calls of its tools and
nothing else it does.

Net posture: filesystem tools are confined to the workspace, the read roots, and
the external files that the user approves in the TUI or ACP; shell calls use
a configured external runner or a probed platform sandbox when one is
available; unapproved unconfined execution never runs silently; host shell
authority requires an approval grant (interactive approval in the TUI/ACP,
and never in headless `pluto run`). The external runner remains responsible
for the strength of its own isolation and cleanup of descendants inside its
boundary. Background jobs remain attached to a live session runtime and are
terminated at session/runtime shutdown, not resumed after process restart.

Existing-file overwrites by `write_file` require matching `read_file` revision
evidence from the current root or child session, or an explicit matching
`expected_sha256`. A child's read ledger is fresh, so the parent's read does
not authorize its overwrite. `write_file` and `edit_file` serialize with
cooperating filesystem-tool writers through the process-wide path lock. An
edit applies when each anchor matches the current bytes exactly once, or at least
once with `replace_all`. A stale record adds a note and refuses nothing.
Mutating calls stage against a pre-image digest and recheck it before commit.
`bash`, editors, and other processes are outside the lock and are not
attributed. A change that lands after the last check and before the rename is
not guaranteed to be detected. See [the `edit_file` small-model friction
notes](plans/done/EDIT_TOOL_SMALL_MODEL_FRICTION.md) for the history of the
rejection messages.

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

`pluto-cli/src/runtime/headless.rs` obtains the engine runtime through `runtime::build_headless`, uses a JSONL event sink, and reads the prompt from a file. Provider, tool, execution-policy, and runner construction remain inside `pluto-engine`. Because headless mode has no authenticated human interaction channel, it records and denies root and child `ApprovalRequested` events. Event records use `pluto.events/v6`, whose child events retain the shared root sequence while carrying their own session/model and parent scope.

## Context assembly and repository instructions

A request is one system message, the history, and then the active plan as an
optional trailing system message. `build_system_message` (`context.rs`) joins
three layers into the system message:

```text
┌ 1 runtime rules ──── concurrency, untrusted content, instruction
│                      precedence, path and external-access rules
├ 2 agent ──────────── prompt, agent name, tool names
└ 3 workspace ──────── workspace root, read roots, repository instructions,
                       skill list
```

Layer 3's instructions come from `instructions/`, which reads `AGENTS.md`
files and never looks for `CLAUDE.md`. `build` (on a blocking thread) and
`build_headless` load them once per runtime generation into a
`SessionPromptSnapshot`; the root and every child runner share that `Arc`, so
the bytes do not change until the runtime is rebuilt. The loader reads ancestor
files itself and adds nothing to the tools' read roots. What it cut or skipped
is reported in `CapabilityReport::instructions`. Sources, limits, and failure
behavior are in [CONFIGURATION.md](CONFIGURATION.md#instructions).

Nested files are attached at one boundary, the runner's tool task, and the tools
know nothing of them:

```text
tool ── ToolOutput.files ──► runner ──► NestedInstructions::attach
                                │              │ claims in Deliveries
                                ▼              ▼
               history: tool result row + `attachment` row (one transaction)
                                │
              ┌─────────────────┴──────────────────┐
   flattened into one tool message        skipped by TUI and ACP replay
        for the provider
```

`NestedInstructions` is the startup search's result and travels in the shared
snapshot. `Deliveries` belongs to one runner. A claim is kept only once the rows
are saved, and is released when trimming or compaction removes the call's
result. An attachment row stays adjacent to its result, so a checkpoint boundary
never falls between them.

Request assembly keeps each durable row id beside its provider `Message` in an
internal request type. The id is never serialized or sent to a provider; the
tool-result row id is the `recall_result` reference. That tool reads one result
row filtered by both the invocation's session and the row id. It does not load
attachment rows or current filesystem instructions, so recalling a file does
not record a file read or authorize a later overwrite.

## Skill discovery

`skills/` turns the skill directories into an immutable `SkillCatalog` and a
list of failures. It takes canonical roots and host-supplied home paths, reads
no environment, and depends on no tool, policy, or prompt code. `build` (on a
blocking thread) and `build_headless` load it once per runtime generation. The
catalog travels in `SessionPromptSnapshot`, so children share it, and is exposed
as `AgentRunner::skills`. Failures go to `CapabilityReport::skills`.
`bounded_file.rs` is the shared way files found on disk are opened. Rules and
limits are in [CONFIGURATION.md](CONFIGURATION.md#skills).

```text
                 SkillCatalog (immutable, one per runtime)
        ┌──────────────────┴───────────────────┐
skills::catalog_block                 tools/skills.rs
  request_frame adds it when          load_skill       from memory
  the view has load_skill             read_skill_file  from disk, via
                                                       SkillEntry::open_file
```

The two tools are ordinary registry entries, added only when the catalog is not
empty, so a session without skills sends what it would without the feature.
`ToolInvocation::offered` carries the caller's exposed names, so a result names no
tool that agent lacks. `open_file` repeats containment at read time and walks
the path with `O_NOFOLLOW`, because the directory can change after discovery.
Neither tool adds a read root or touches the read ledger.

## Request sizing, summarization, and trimming

`spawn_llm_task` (`agent/runner/tasks.rs`) resolves a provenance-aware history
policy before each provider request. Automatic sizing reserves bounded output
and safety headroom, accounts for the system prompt, enabled tool schemas, and
plan text, then converts the remaining input allowance with the fixed
three-bytes-per-token estimator. Explicit `max_history_bytes` remains an
independent history cap, but a request whose cap exceeds the estimated room
beside that overhead fails with `AgentError::Configuration` before any provider
call, as does an automatic budget leaving under 4 KiB of history
(`agent/runner/frame.rs`; the same check guards selection switches and runtime
construction). `build_headless` fails on it. `build`, which serves interactive
hosts, succeeds and records it in `CapabilityReport::request_budget`; the check
before each request remains the guard. The engine emits `ContextSnapshot` from the exact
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
Before reserving a summary request, the runner compares the maximum possible
reclaim at that boundary with the required reclaim, counting pinned prompts, a
minimum-size summary, and the retained tail. A summary is skipped when even
that upper bound is too small. The summary stream also has an overall deadline
of three configured model-silence intervals; a response that exceeds it follows
the provider-failure trim path, while per-event silence limits remain unchanged.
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

When `recall_result` is available, assembly adds an ephemeral index to the
active checkpoint from the rows it covers. It omits results smaller than 512
bytes and `recall_result` results, and each entry shows the reference, tool,
and a short visible form of the arguments. The newest eligible results win;
entries are displayed oldest first, within 2 KiB, with a count of eligible
entries left out. The list is regenerated from the covered rows after reload,
counts with the checkpoint message, and is not sent to the summarizer.

An elided tool result becomes `[N bytes of <tool> output cleared to fit the
request budget. Call recall_result with ref "rM" to see it again.]` when the
active agent has that tool. Otherwise the note ends after the first sentence;
it never recommends repeating a call. If a recalled result is later elided,
its note names the reference that was requested. A result is elided only when
the note is shorter than its content. Dropping a whole message also drops its
reference.

Trim mode skips the summary request and applies the budget directly. Off
disables future summary requests, the automatic window-derived budget, and
fallback trim; an explicit agent history cap still applies. Trimming can
replace old tool results with a stub or omit old messages. For every elided
tool call, `ExecutionContext::forget_read` removes the associated path record
from the read ledger (`tools/context.rs`, `ReadLedger`), so a later overwrite
cannot rely on a revision whose result left the active request.

### Prompt-cache prefix

A provider cache reuses a request only up to the first byte that differs. With
no trim or compaction, each request repeats the previous one's messages, apart
from the plan tail, and sends the same `tools` bytes. The system message comes
from the startup snapshot, tool schemas are sorted by name and key, and history
is read back from rows that are only appended to. On-demand MCP searches and
calls append to history; they do not change the system message or `tools`.

Expected to change the prefix:

| Cause | First difference |
| --- | --- |
| Agent switch, new runtime generation | system, `tools`, trim note, or reference-index availability |
| Compaction | checkpoint, pins, or generated reference index |
| First new prompt in the tail, same checkpoint | the dropped second pin |
| On-demand MCP search or call | history tail; system and `tools` stay byte-identical |
| First message with reasoning in the window | earlier bare assistant messages gain empty reasoning keys, once |
| Last reasoning message leaves the window | those keys disappear |
| Trim | see below |

A trim is recomputed from the history on each request, with nothing stored. It
folds over the call groups in order (`Cut` in `context.rs`), so a longer history
only continues the decision for a shorter one:

- The decision changes when the history crosses another step of `budget / 2`
  bytes past the budget. Each change reclaims that many bytes, so every request
  until the next step extends the previous one.
- A change only elides or drops more. Nothing comes back.
- When the protected prefix, the pinned prompts and the newest group exceed about
  half the budget, a step cannot reclaim its whole target. The request is then
  rewritten as soon as it stops fitting, which can be before the next step.

The checkpoint reference index is stable for the same checkpoint, including
after a session reload. Its bytes are part of the checkpoint message, so adding
the index cannot rewrite later requests independently of a new checkpoint.

Those promises hold for appended history under one budget. A different budget
(model, agent, or overhead change) or a different active view (checkpoint, or
the dropped second pin above) decides afresh.

An automatic budget reserves plan text in whole steps of up to 4 KiB, at most a
sixteenth of the history room, so an ordinary plan edit leaves the trim budget
alone. `/context` reports the room beside the actual plan; trimming can start up
to one step below it. A window too small to spare a step uses the exact room,
and a plan edit there can rewrite the history.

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
and the options in the call's `ApprovalOffer`. An unknown option denies the
call, and an option the call was not offered refuses it.

The implementation advertises durable `session/load`, HTTP MCP, and additional
directories. See [ACP session inputs](CONFIGURATION.md#acp-session-inputs) for
the supported request values and their behavior.

A file resource link is resolved
against the canonical session `cwd`; when the client advertises
`fs.readTextFile`, Pluto requests the content from the client first so unsaved
editor buffers are visible, then falls back to a local file within the
workspace or an additional read root if that request fails. Other resource URI
schemes are rejected. Pluto's built-in tools use the session path policy, with
additional roots available to read, list, and search. ACP transcript resume is
supported across processes; in-flight provider/tool work is reconciled as
interrupted and never resumed implicitly.

On boot, persisted `AwaitingLlm`, `AwaitingApproval`, or `ExecutingTools` state is stale because no task survives the old process. Startup reconciles it idempotently with `ProcessEnded` before transcript restoration, restores partial reasoning/content and cancelled tools, and starts the actor in editable `Idle`. It never implicitly restarts provider or tool work. Graceful shutdown uses the same reconciliation path.

## Providers

`pluto-engine/src/providers/mod.rs` defines `LlmProvider` (`stream(history, tools, options) -> TokenStream`) and `build_registry()`, which builds one provider instance per configured endpoint and per merged catalog entry. Implementations: `openai::OpenAiCompatibleProvider` (used for OpenRouter, OpenCode Zen, OpenCode Go, LM Studio, and any OpenAI-compatible endpoint), and `openrouter` (a thin constructor over it). There is no working Google provider; `[providers.google]` parses only so it can be rejected at the point of use. All speak SSE and parse into the shared `StreamEvent` enum (`TextChunk`, `ReasoningChunk`, `ToolCalls`, `Done{stop_reason, usage}`, `Error`). Credential env vars are read once at registry construction (`OPENROUTER_API_KEY`, `DUMMY_KEY` for LM Studio, `OPENCODE_API_KEY` for OpenCode Zen, `OPENCODE_GO_API_KEY` for OpenCode Go) and the same variable names are what `credential_environment()` feeds to `ExecutionPolicy::excluded_environment` for `bash` to strip.

A provider instance is bound to one model and carries that model's capabilities — its `ReasoningStyle` and whether it accepts tools. Request construction reads them rather than branching on the provider's name, because the reasoning wire shape is a property of the model, not the endpoint: one endpoint serves models wanting `reasoning: {effort}`, models wanting `reasoning_effort`, and models that reject both.

## UI layer

The UI maps turn outcomes and modal state to OSC 7501 reports; `pluto-tui` validates and encodes them through the frame backend between transactions, with cleanup on exit and unwind. Only fixed messages are sent; user and model text is never sent.

`pluto-cli/src/ui/` is a reducer-style TUI built on the `pluto-tui` framework, which is itself built directly on `crossterm` (terminal control, key events) — **not** `rustyline`. `UiState::reduce(UiEvent) -> UiEffect` is the single dispatcher; `Screen` composes private owners for the transcript, composer/palette, selection, modals, turn clocks, token and context accounting, statusline, and refresh provenance. The engine's provider-neutral `ContextSnapshot` is the sole source for `/context` sizing details and supplies the full context window used by the status meter; that meter reports latest main-request input tokens against the window, while `/context` alone shows byte demand and the reservation-adjusted budget. Auxiliary summarization usage updates cumulative spend without overwriting main-request occupancy. The live “Summarizing context…” indicator is transient, while success and fallback outcomes are cemented transcript records, including generic markers restored for persisted checkpoints. Component behaviors (`InputBehavior`, `PaletteBehavior` in `components/`) mutate those owners through local APIs or named cross-owner transitions and return `UiEffect`s that `runtime/effects.rs` executes against the runner, database, theme, or process. Rendering is a `Frame` of region-tagged `RenderLine`s (`Cement` / `Live` / `Palette` / `InputChrome` / `InputContent` / `Status`), composed in `pluto-cli/src/ui/view/layout.rs` and turned into terminal bytes by `pluto-tui`'s `render.rs`/`frame.rs`/`backend.rs`. Assistant markdown is rendered by `pluto-tui/src/markdown.rs` (behind the crate's default-off `markdown` feature, which pluto-cli enables), which walks a `pulldown-cmark` pull parser into rows of `Span`s carrying a semantic `Style` that the encoder turns into SGR bytes. `termimad` is **not** used and is not a dependency of any crate in the workspace. `Span::RawAnsi` survives for pre-styled fragments but is no longer how markdown arrives; `pluto-tui/src/markdown.rs` records why that changed. See `pluto-cli/src/ui/ARCHITECTURE.md` for the full rendering pipeline; this document does not restate it.

## Configuration

`pluto-engine/src/config.rs`'s `EngineConfig` (loaded from `~/.pluto/config.toml`) holds: `providers` (per-endpoint base URL/credential config), `models` (a catalog of selectable model entries, each naming a provider and a wire model id), `default_model`, `tools` (`ToolsConfig` — timeouts, output/file size limits), `mcp` (`McpConfig` — MCP servers; one bad entry never fails the load), `agents` (user-defined `AgentSpec`s beyond the built-in `build`/`plan`; see also `~/.pluto/agents/*.md`, documented in `docs/AGENTS_AUTHORING.md`), and `log_level`. There is no `profiles`/`overrides` section in this struct — the old document's claim of "profiles, overrides" tools sections does not match the current shape of `EngineConfig`.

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

Anything not stated above as verified should not be assumed. In particular:
there are no pre-declared argument-pattern policies, workspace trust levels,
bundled container backend, sandbox for MCP servers, or
cross-process resume of an in-flight operation or background shell job. A TUI
answer covers the exact retained batch, or one call of an MCP tool, while an ACP
answer covers one call.
Isolation is only as strong as the sandbox backend that actually runs the
command.
