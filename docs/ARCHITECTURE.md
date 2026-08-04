# Pluto High-Level Architecture

*Generated autonomously by Pluto.*

```text
┌─────────────────────────────────────────────────────────────────────┐
│                        pluto-cli (REPL)                             │
│  ┌──────────────┐  ┌───────────────┐  ┌─────────────────────────┐  │
│  │  rustyline   │  │   termimad    │  │  tracing-subscriber     │  │
│  │  (input)     │  │   (render)    │  │  (logging)              │  │
│  └──────┬───────┘  └───────┬───────┘  └────────────┬────────────┘  │
│         │                  │                       │               │
│         └────────────┬─────┴───────────────────────┘               │
│                      ▼                                             │
│              ┌───────────────┐                                     │
│              │  Agent::run   │                                     │
│              │  _loop()      │                                     │
│              └───────┬───────┘                                     │
└──────────────────────┼──────────────────────────────────────────────┘
                       │
                       ▼
┌──────────────────────────────────────────────────────────────────────┐
│                     pluto-engine (Core)                              │
│                                                                      │
│  ┌─────────────────────────────────────────────────────────────┐     │
│  │                      Agent                                  │     │
│  │  ┌──────────┐  ┌──────────┐  ┌──────────────┐  ┌──────────┐ │     │
│  │  │ Awaiting │→ │ Thinking │→ │AwaitingTool  │→ │Executing │ │     │
│  │  │   User   │  │          │  │ Confirmation │  │  Tool    │ │     │
│  │  └──────────┘  └──────────┘  └──────────────┘  └──────────┘ │     │
│  │       ↑                                              │      │     │
│  │       └──────────────────────────────────────────────┘      │     │
│  └──────────┬──────────────────────┬─────────────┬─────────────┘     │
│             │                      │             │                   │
│     ┌───────▼────────┐    ┌───────▼─────────┐   ┌▼────────────────┐ │
│     │ HistoryStore   │    │ SecurityManager │   │  ToolRegistry   │ │
│     │ ─────────────  │    │ ─────────────── │   │ ─────────────── │ │
│     │ load_history() │    │ get_permission()│   │ schemas()       │ │
│     │ save_message() │    └───────┬─────────┘   │ execute_call()  │ │
│     │ get_state()    │            │             └───────┬─────────┘ │
│     │ update_state() │    ┌───────▼──────────┐          │           │
│     └───────┬────────┘    │  ExecutionContext│          │           │
│             │             │  (sandbox root)  │          │           │
│     ┌───────▼────────┐    │                  │          │           │
│     │ SqliteStore    │    │ resolve_sandbox()│          │           │
│     │ (SQLite DB)    │    └──────────────────┘          │           │
│     └────────────────┘                                  │           │
│                                                         │            │
│  ┌──────────────────────────────────────────────────────▼───────┐    │
│  │                   Tool Registry (dyn Tool)                   │    │
│  │  ┌────────────┐ ┌─────────────┐ ┌────────┐ ┌────────────┐   │    │
│  │  │ ReadFile   │ │ WriteFile   │ │ EditFile │ │  Bash      │   │    │
│  │  └────────────┘ └─────────────┘ └────────┘ └────────────┘   │    │
│  └──────────────────────────────────────────────────────────────┘    │
│                                                                      │
│  ┌──────────────────────────────────────────────────────────────┐    │
│  │               LlmProviderRegistry (dyn LlmProvider)          │    │
│  │  ┌────────────────────────┐  ┌────────────────────┐          │    │
│  │  │ OpenAiCompatibleProvider│  │  GoogleProvider    │          │    │
│  │  │ ────────────────────── │  │ ────────────────── │          │    │
│  │  │ stream()               │  │ stream()           │          │    │
│  │  │   → Rx<StreamEvent>    │  │   → Rx<StreamEvent>│          │    │
│  │  └────────────────────────┘  └────────────────────┘          │    │
│  └──────────────────────────────────────────────────────────────┘    │
│                                                                      │
│  ┌────────────────────┐  ┌────────────────────┐                     │
│  │   EngineConfig     │  │   repomap          │                     │
│  │  (pluto.toml)      │  │  (AST scanning)    │                     │
│  │                    │  │                    │                     │
│  │ profiles, overrides│  │ scan_workspace()   │                     │
│  │ tools sections     │  │ assemble()         │                     │
│  └────────────────────┘  └────────────────────┘                     │
└──────────────────────────────────────────────────────────────────────┘
                       │
                       ▼
┌──────────────────────────────────────────────────────────────────────┐
│                     External Services                                │
│  ┌─────────────────────────┐  ┌───────────────────────────────┐     │
│  │  OpenAI API Format      │  │  Google Gemini API            │     │
│  │  (chat/completions SSE) │  │  (generateContent SSE)        │     │
│  └─────────────────────────┘  └───────────────────────────────┘     │
└──────────────────────────────────────────────────────────────────────┘
```

## Key data flow

1. `pluto-cli` boots the REPL, reads user input via `tokio::io::stdin`, and calls `Agent::run_loop()`.
2. `Agent` is a state machine (`AwaitingUser` → `Thinking` → `AwaitingToolConfirmation` → `ExecutingTool` → `Finished`).
3. In `Thinking`, the active `LlmProvider` is called via `stream()` with the full message history and tool schemas. It yields a `tokio::sync::mpsc::Receiver<StreamEvent>`, which emits `TextChunk`, `ToolCallChunk`, and `ToolCallFinalized` events back to the UI in real-time.
4. When tool calls are requested, the `SecurityManager` intercepts them to evaluate `PermissionProfile` baselines, argument-level overrides, and `Workspace Trust`. Tools that require human verification transition the agent to `AwaitingToolConfirmation`.
5. In `ExecutingTool`, all approved tools run in parallel via `futures::join_all`. Each tool receives the `ExecutionContext` for sandbox resolution.
6. `ExecutionContext::resolve_sandboxed()` canonicalizes every path (resolving symlinks + `..`) and enforces the workspace root boundary before any filesystem access.
7. `HistoryStore` (backed by `SqliteStore`) persists messages and agent state to disk across reboots.
8. `repomap` scans the workspace tree and builds a structural AST summary fed into the system prompt context.
