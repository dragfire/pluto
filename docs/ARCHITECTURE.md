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
│                            builds ExecutionPolicy + ExecutionContext,  │
│                            builds LlmProviderRegistry, opens SqliteStore│
│  runtime/session.rs     — wires store+providers+tools+context into     │
│                            an AgentRunner (assemble())                 │
│  runtime/event_loop.rs  — interactive frontend: crossterm input,       │
│                            drives ui::UiState, forwards AgentEvent     │
│  runtime/headless.rs    — non-interactive `pluto run`: same engine,    │
│                            JSONL event sink instead of a terminal      │
│  runtime/effects.rs     — UiEffect handlers (runner calls, db, theme)  │
│  runtime/renderer.rs    — frame -> terminal bytes                     │
│                                                                         │
│  ui/ (state.rs, contract.rs, command.rs, components/, view.rs,         │
│       render.rs, frame.rs, backend.rs, driver.rs, term.rs)             │
│       — reducer-based TUI: UiState::reduce(UiEvent) -> UiEffect,        │
│         crossterm for terminal I/O and key events, pulldown-cmark      │
│         (ui/markdown.rs) for markdown -> semantically styled rows      │
└──────────────────────────────┬──────────────────────────────────────────┘
                                │ AgentInput::Prompt / CancelRequested
                                │ (mpsc channel)
┌──────────────────────────────▼──────────────────────────────────────────┐
│ pluto-engine (library)                                                 │
│                                                                         │
│  agent.rs                                                              │
│    AgentRunner<H: HistoryStore>::run_loop()  — single-task actor,      │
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
│    bash.rs     — BashTool: unrestricted `sh -c`, substring blacklist   │
│    fs/         — ReadFile, WriteFile, EditFile, ListDirectory          │
│    search.rs   — SearchFilesTool                                      │
│    diff.rs     — diff rendering helper for edit_file output            │
│                                                                         │
│  store/         — HistoryStore trait; SqliteStore (sqlx + SQLite)      │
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

Verified against: `pluto-cli/src/runtime/bootstrap.rs`, `session.rs`,
`event_loop.rs`, `headless.rs`; `pluto-engine/src/agent.rs`; `providers/mod.rs`;
`tools/mod.rs`, `tools/context.rs`, `tools/bash.rs`; `store/mod.rs`;
`config.rs`; `pluto-cli/Cargo.toml` (crossterm 0.29 dependency, no rustyline).

A `repomap` crate exists at the workspace root (`repomap/src/lib.rs`, `RepoMap::scan_workspace()` / `assemble()`) but nothing in `pluto-engine` or `pluto-cli` calls it (`grep -rn repomap pluto-engine/src pluto-cli/src` finds no references). It is not part of the running system — dead code, not a wired-in component. The old document's claim that it feeds the system prompt was false.

## Agent state machine (verified: `pluto-engine/src/agent.rs:308`)

The real `AgentState` enum has exactly four variants:

```text
       Prompt                                  calls.is_empty()
  ┌──────────────┐                         ┌───────────────────┐
  │              ▼                         ▼                    │
┌─────┐   ┌─────────────┐   LlmCompleted(calls) not empty  ┌──────────────┐
│Idle │──▶│ AwaitingLlm │──────────────────────────────────▶│ExecutingTools│
└─────┘   │(phase:      │                                   │(pending: set │
   ▲      │ Connecting/ │◀──────────────────────────────────│ of call ids) │
   │      │ Streaming/  │   pending empties (all tools done) └──────┬───────┘
   │      │ Reasoning)  │                                           │
   │      └──────┬──────┘                                CancelRequested
   │             │ LlmFailed                                        │
   │             ▼                                                  ▼
   │        ┌─────────┐                                          Idle
   │ Prompt │Faulted  │
   └────────│(message)│
            └─────────┘
```

- `Idle` — no turn in progress.
- `AwaitingLlm { phase }` — an LLM stream is in flight (`spawn_llm_task`); `phase` is a data field (`Connecting` / `Streaming` / `Reasoning`), not a separate state — this collapsed a former three-state `Thinking`/`Streaming`/`Reasoning` split because the transition arms were identical (see the doc comment above `AgentState` in `agent.rs`).
- `ExecutingTools { pending }` — one or more tool calls running concurrently; `pending` is the set of call IDs not yet reported back.
- `Faulted(String)` — recoverable failure (network error, max-turns exhaustion, unknown provider, a tool call outside the agent's `ToolFilter`). A `Prompt` while `Faulted` starts a fresh turn.

There is **no `AwaitingToolConfirmation` state and no `Thinking`/`Finished` state** — those never existed in this codebase; the old document invented a five-state machine that does not match `transition()` (`agent.rs:1285`).

Pure transition logic lives in the standalone `transition(state, input) -> state` function (`agent.rs:1285`), performing no I/O. `AgentRunner::run_loop` (`agent.rs:715`) drives it: it receives `AgentInput` on an mpsc channel, calls `transition`, persists the new state to `HistoryStore` only when the state's *variant* changes (not on `phase` changes within `AwaitingLlm`), and reacts to the previous/next state pair to spawn background tasks or emit `AgentEvent`s.

## Tool dispatch: concurrent `tokio::spawn`, not `futures::join_all`

When `LlmCompleted` carries a non-empty `calls` list, `run_loop` emits one `AgentEvent::ToolBatch` announcing the whole batch, then calls `self.spawn_tool_task(...)` **once per call** (`agent.rs`, the `AwaitingLlm -> ExecutingTools` arm), each producing its own `tokio::task::JoinHandle` stored in a `HashMap<ToolCallId, JoinHandle>`. This is not `futures::join_all` — the old document's claim was wrong on the specific primitive. The practical difference matters: because each call is an independently-tracked task, `CancelRequested` can `.abort()` each handle individually (`run_loop`'s `ExecutingTools` cancel arm), rather than needing the whole joined future to resolve.

Each `spawn_tool_task` (`agent.rs:1200`) emits `ToolStarted`, calls `ToolRegistry::execute_call`, emits `ToolResult`, persists the result as a `Role::Tool` message, and reports `ToolCompleted`/`ToolFailed` back on the input channel. **No permission or confirmation check happens here** — the doc comment on `spawn_tool_task` states explicitly: "`run_loop` guarantees that only allowed tool calls reach this method... No permission check is performed here." The only gate before a tool call is spawned is the `ToolFilter` check performed earlier in `run_loop`, on `LlmCompleted`, against the agent's static `allowed_tools()`.

## Security posture — read this before assuming isolation

**There is no `SecurityManager`, no `PermissionProfile`, no per-argument override system, and no `Workspace Trust` concept anywhere in this codebase.** A search for `SecurityManager` over `pluto-engine` and `pluto-cli` returns nothing. The old document described a human-confirmation gate (`AwaitingToolConfirmation`) that has never existed. The actual gates are:

1. **`ToolFilter`** (`agent.rs`, `pub enum ToolFilter { All, Subset(Vec<String>), None }`) — a static, per-`AgentSpec` allowlist checked once, when the model's tool calls arrive. It answers "may this agent type call this tool at all," not "should this specific invocation be allowed to touch this path/run this command." Calls outside the filter fault the whole turn (`run_loop`'s `LlmCompleted` handling, which turns a disallowed call into `LlmFailed`).
2. **`ExecutionContext` path confinement** (`tools/context.rs`) — real and enforced for every filesystem tool. `resolve_existing` and `resolve_write_target` both canonicalize the target (`std::fs::canonicalize`), reject paths containing `..` components before that, and then require the canonical result to `starts_with(&self.workspace_root)` (`ensure_in_workspace`). All four fs tools route through this: `read.rs:87`, `edit.rs:54`, `list.rs:74` call `resolve_existing`; `write.rs:69` calls `resolve_write_target`. This is genuine sandboxing for filesystem access — it is the one place the old document's confidence was earned.
3. **`bash`'s sandbox is not a sandbox** (`tools/bash.rs`). It runs the command with `sh -c <command>`, `current_dir` set to the workspace root, with:
   - a **hardcoded substring blacklist** (`"sudo "`, `"su "`, `"mkfs"`, `"passwd"`, `"rm -rf /"`, `"chown -R"`) checked with `.contains()` — trivially bypassed (`rm -rf /*`, quoting, absolute paths elsewhere on disk, `bash -c` obfuscation, etc. all pass);
   - a **timeout** (`ExecutionPolicy::command_timeout`, default 15s, configurable via `[tools] command_timeout_secs`) that kills the process group on expiry;
   - **provider credential env vars stripped** (`ExecutionPolicy::excluded_environment`, populated from `providers::credential_environment`) so the subprocess cannot echo back the API key this process authenticates with.
   Beyond that, the shell is unrestricted: it can read, write, or delete anything the host OS permissions allow the running user to touch, anywhere on the filesystem, and can reach the network. There is no chroot, container, namespace, or seccomp filter. `current_dir` is a starting point, not a boundary — `cd /; rm -rf something-outside-workspace` runs exactly as typed. `BashTool::description()` currently reads `"Executes a bash command in a sandboxed shell process..."`; that description is accurate only in the narrow sense that stdin/stdout are piped and a process group is used for cleanup — it is not sandboxed against destructive or exfiltrating commands. (If a concurrent change has updated this description string, take that text as authoritative over the wording quoted here; the behavior to verify against is what matters — no invocation authorization, no path/command restriction beyond the blacklist.)
4. **No invocation-time authorization step of any kind.** Once a tool call passes the static `ToolFilter`, it runs. There is no confirmation prompt, no risk scoring, no diff-preview-then-approve step for `write_file`/`edit_file`/`bash`. Compare this to what the old document claimed (`AwaitingToolConfirmation`, argument-level overrides) — none of it is implemented. **Planned/not implemented**: an approval step ahead of tool execution is a plausible future addition, not something a reader should assume exists today.

Net posture: filesystem tools are confined to the workspace; `bash` is not confined at all beyond a weak blacklist and a timeout; nothing asks the user (or any policy engine) before either kind of tool runs.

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
                          spawn_llm_task: loads history (trim_history
                            applies the byte budget), prepends system
                            message, calls provider.stream(history, schemas)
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
                 AgentEvent::TurnComplete   AgentState: AwaitingLlm -> ExecutingTools
                                             AgentEvent::ToolBatch, then per call:
                                             spawn_tool_task -> ToolRegistry::execute_call
                                             AgentEvent::{ToolStarted,ToolResult}
                                             result saved as Role::Tool message
                                                          │
                                     pending empties: ExecutingTools -> AwaitingLlm
                                             (spawn_llm_task runs again, closing the loop)
```

Verified against `pluto-cli/src/runtime/event_loop.rs`, `pluto-cli/src/runtime/effects.rs`, and the `run_loop`/`spawn_llm_task`/`spawn_tool_task` bodies in `pluto-engine/src/agent.rs`.

## Data flow: headless (`pluto run`)

`pluto-cli/src/runtime/headless.rs` builds the same `AgentRunner` via `runtime::session::assemble` (same `ExecutionContext`, same `ToolRegistry`, same FSM) but replaces the terminal frontend with a JSONL event sink (`EventRecord`, schema `pluto.events/v1`) written to a file or stdout, and reads the prompt from a file rather than an interactive loop. There is no separate security model for headless mode — it goes through the identical `ExecutionContext`/`ToolFilter` gates described above.

## History trimming and the read ledger

`spawn_llm_task` (`agent.rs`) calls `trim_history` against a byte budget (`Agent::max_history_bytes()`, defaulting to `DEFAULT_MAX_HISTORY_BYTES = 128 KiB`, or derived from a model's advertised context window via `history_budget_bytes`). Trimming elides old tool results to a stub or drops old messages outright. `ExecutionContext::forget_read` is called for every elided `read_file` result's path so the read ledger (`tools/context.rs`, `ReadLedger`) stops claiming "unchanged since you read it" for a file the model can no longer see in its context — otherwise the elision and the ledger's cache-of-record answer would deadlock the model out of ever re-reading the file. This has no security implication; it is a correctness mechanism for keeping tool-result caching honest under context pressure.

## Persistence

`pluto-engine/src/store/` defines the `HistoryStore` trait (`load_history`, `save_message`, `get_state`, `update_state`, plus session listing) and `SqliteStore`, a `sqlx`-backed SQLite implementation. `AgentState` is persisted as JSON only on variant change (see FSM section above). On boot, `run_loop` treats a persisted `AwaitingLlm`/`ExecutingTools` state as an interrupted operation from a previous process and immediately coerces it to `Faulted` (`agent.rs`, top of `run_loop`) — there is no live task behind a freshly-loaded in-flight state, so continuing to treat it as live would wedge the session. The doc comment on `run_loop` flags this as an **open item**: this recovery-on-boot behavior is currently masked because the `agent_states` table is wiped at startup (Phase 0); a durable "resume across restarts" story needs a reconcile-on-boot decision before that wipe is relaxed. Treat cross-restart durability as **planned/not implemented**, not as a working feature.

## Providers

`pluto-engine/src/providers/mod.rs` defines `LlmProvider` (`stream(history, tools) -> TokenStream` plus optional `context_length()`) and `build_registry()`, which builds one provider instance per configured endpoint and per catalog entry in `EngineConfig::models`. Implementations: `openai::OpenAiCompatibleProvider` (used for OpenCode, LM Studio, and any OpenAI-compatible endpoint), `google::GoogleProvider`, `openrouter` (thin wrapper over the OpenAI-compatible client pointed at OpenRouter's API). All speak SSE and parse into the shared `StreamEvent` enum (`TextChunk`, `ReasoningChunk`, `ToolCalls`, `Done{stop_reason, usage}`, `Error`). Credential env vars are read once at registry construction (`OPENROUTER_API_KEY`, `GEMINI_API_KEY`, `DUMMY_KEY` for LM Studio, `OPENCODE_API_KEY`) and the same variable names are what `credential_environment()` feeds to `ExecutionPolicy::excluded_environment` for `bash` to strip.

## UI layer

`pluto-cli/src/ui/` is a reducer-style TUI built directly on `crossterm` (terminal control, key events) — **not** `rustyline`. `UiState::reduce(UiEvent) -> UiEffect` is the single dispatcher; component behaviors (`InputBehavior`, `PaletteBehavior`, etc. in `components/`) mutate a centralized `Screen` and return `UiEffect`s that `runtime/effects.rs` executes against the runner, database, theme, or process. Rendering is a `Frame` of region-tagged `RenderLine`s (`Cement` / `Live` / `Palette` / `InputChrome` / `InputContent` / `Status`), composed in `view.rs` and turned into terminal bytes by `render.rs`/`frame.rs`/`backend.rs`. Assistant markdown is rendered by `ui/markdown.rs`, which walks a `pulldown-cmark` pull parser into rows of `Span`s carrying a semantic `Style` that the encoder turns into SGR bytes. `termimad` is **not** used and is not a dependency of any crate in the workspace — `pluto-cli/src/ui/ARCHITECTURE.md` and `docs/ROADMAP.md` still name it, and both are stale on this point. `Span::RawAnsi` survives for pre-styled fragments but is no longer how markdown arrives; `ui/markdown.rs` records why that changed. See `pluto-cli/src/ui/ARCHITECTURE.md` for the full rendering pipeline; this document does not restate it.

## Configuration

`pluto-engine/src/config.rs`'s `EngineConfig` (loaded from `~/.pluto/config.toml`) holds: `providers` (per-endpoint base URL/credential config), `models` (a catalog of selectable model entries, each naming a provider and a wire model id), `default_model`, `tools` (`ToolsConfig` — timeouts, output/file size limits), `agents` (user-defined `AgentSpec`s beyond the built-in `build`/`plan`), and `log_level`. There is no `profiles`/`overrides` section in this struct — the old document's claim of "profiles, overrides" tools sections does not match the current shape of `EngineConfig`.

## What this document does not claim

Anything not stated above as verified should not be assumed. In particular: no tool-invocation approval workflow, no argument-level permission overrides, no workspace trust levels, no sandboxing for `bash` beyond the blacklist/timeout/env-stripping described, and no cross-process resume for a persisted in-flight FSM state.
