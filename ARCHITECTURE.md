# Pluto High-Level Architecture

*Generated autonomously by Pluto (openrouter/owl-alpha).*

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
│  │  ┌──────────┐  ┌──────────┐  ┌──────────┐  ┌──────────┐   │     │
│  │  │ Awaiting │→ │ Thinking │→ │Executing │→ │ Finished │   │     │
│  │  │   User   │  │          │  │  Tool    │  │          │   │     │
│  │  └──────────┘  └──────────┘  └──────────┘  └──────────┘   │     │
│  │       ↑                              │                      │     │
│  │       └──────────────────────────────┘                      │     │
│  └──────────┬──────────────────────┬───────────────────────────┘     │
│             │                      │                                 │
│     ┌───────▼────────┐    ┌───────▼─────────┐                       │
│     │ HistoryStore   │    │  ToolRegistry   │                       │
│     │ ─────────────  │    │ ─────────────── │                       │
│     │ load_history() │    │ schemas()       │                       │
│     │ save_message() │    │ execute_call()  │                       │
│     │ get_state()    │    │                 │                       │
│     │ update_state() │    │                 │                       │
│     └───────┬────────┘    └───────┬─────────┘                       │
│             │                     │                                  │
│     ┌───────▼────────┐    ┌───────▼──────────┐                      │
│     │    MockDb      │    │  ExecutionContext│                      │
│     │  (in-memory)   │    │  (sandbox root)  │                      │
│     │                │    │                  │                      │
│     │ messages: Vec  │    │ resolve_sandbox()│                      │
│     │ states:  Map   │    │                  │                      │
│     └────────────────┘    └──────────────────┘                      │
│                                                                      │
│  ┌──────────────────────────────────────────────────────────────┐    │
│  │                   Tool Registry (dyn Tool)                   │    │
│  │  ┌────────────┐ ┌─────────────┐ ┌────────┐ ┌────────────┐   │    │
│  │  │ ReadFile   │ │ WriteFile   │ │ Bash   │ │  ListDir   │   │    │
│  │  │ Tool       │ │ Tool        │ │ Tool   │ │  Tool      │   │    │
│  │  └────────────┘ └─────────────┘ └────────┘ └────────────┘   │    │
│  └──────────────────────────────────────────────────────────────┘    │
│                                                                      │
│  ┌──────────────────────────────────────────────────────────────┐    │
│  │               LlmProviderRegistry (dyn LlmProvider)          │    │
│  │  ┌────────────────────┐  ┌────────────────────┐             │    │
│  │  │ OpenRouterProvider │  │  GoogleProvider    │             │    │
│  │  │ ────────────────── │  │ ────────────────── │             │    │
│  │  │ send_messages()    │  │ send_messages()    │             │    │
│  │  │   → Text           │  │   → Text           │             │    │
│  │  │   → ToolCalls      │  │                    │             │    │
│  │  └────────────────────┘  └────────────────────┘             │    │
│  └──────────────────────────────────────────────────────────────┘    │
│                                                                      │
│  ┌────────────────────┐  ┌────────────────────┐                     │
│  │   EngineConfig     │  │   repomap          │                     │
│  │  (pluto.toml)      │  │  (AST scanning)    │                     │
│  │                    │  │                    │                     │
│  │ agent, providers,  │  │ scan_workspace()   │                     │
│  │ tools sections     │  │ assemble()         │                     │
│  └────────────────────┘  └────────────────────┘                     │
└──────────────────────────────────────────────────────────────────────┘
                       │
                       ▼
┌──────────────────────────────────────────────────────────────────────┐
│                     External Services                                │
│  ┌─────────────────────────┐  ┌───────────────────────────────┐     │
│  │  OpenRouter API         │  │  Google Gemini API            │     │
│  │  (chat/completions)     │  │  (generateContent)            │     │
│  └─────────────────────────┘  └───────────────────────────────┘     │
└──────────────────────────────────────────────────────────────────────┘
```

## Key data flow

1. `pluto-cli` boots the REPL, reads user input via `rustimad`/`rustyline`, and calls `Agent::run_loop()`.
2. `Agent` is a state machine (`AwaitingUser` → `Thinking` → `ExecutingTool` → `Finished`). Each `step_agent()` call advances one state transition.
3. In `Thinking`, the active `LlmProvider` (OpenRouter or Gemini) is called with the full message history and tool schemas. It returns either `Text` (terminal response) or `ToolCalls` (parallel execution request).
4. In `ExecutingTool`, all requested tools run in parallel via `futures::join_all`. Each tool receives the `ExecutionContext` for sandbox resolution.
5. `ExecutionContext::resolve_sandboxed()` canonicalizes every path (resolving symlinks + `..`) and enforces the workspace root boundary before any filesystem access.
6. `HistoryStore` (`MockDb` currently) persists messages and agent state. The plan is to swap in `SqliteStore` via `sqlx`.
7. `repomap` scans the workspace tree and builds a structural summary fed into the system prompt context.
