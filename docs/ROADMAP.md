# Pluto Roadmap & Technical Debt

## Completed

- [x] Parallel tool execution (`futures::join_all`)
- [x] Typed API parsing (structured serde structs for OpenRouter)
- [x] TOML configuration (`pluto.toml`)
- [x] Tool schemas + descriptions (OpenAI-compliant JSON envelopes)
- [x] Tool call correlation (`tool_call_id` in history)
- [x] `ReadFileTool` with workspace sandboxing
- [x] `WriteFileTool` with `ExecutionContext` sandbox
- [x] `BashTool` with output truncation and exit code handling
- [x] `ExecutionContext` with `resolve_sandboxed()` path helper
- [x] `pluto-cli` REPL with `rustyline` and `termimad` rendering
- [x] `max_iterations` guard in the agent loop
- [x] Rename project from `octree` to `pluto`
- [x] Serde derives on all domain types (`AgentState`, `ToolCall`, `Message`, `Role`)
- [x] `ListDirTool` for directory inspection
- [x] Agent autonomous sandbox security audit & canonicalize patch
- [x] Streaming architecture — refactored `LlmProvider` to return a token stream
- [x] `AgentEvent` enum and `tokio::sync::broadcast` event bus (in CLI)
- [x] `SqliteStore` — replaced `MockDb` with `sqlx` + SQLite persistence
- [x] Architecture design for `SecurityManager` (Tool permission profiles, overrides, profiles)

## Up Next

- [ ] Google Provider completion (implement `stream()` and JSON tools for Gemini)
- [ ] Implement `SecurityManager` and `AwaitingToolConfirmation` state mechanics
- [ ] Implement the "Typed + Dyn Trait Split" pattern for tools (`TypedTool` vs `DynTool`) to remove JSON schema boilerplate
- [ ] Implement **VCR / WireMock Testing Strategy**:
  - Create a `MockProvider` (using `wiremock` pattern) for high-concurrency parallel agent stress testing.
  - Finalize parallel agent stress testing with a `Builder` pattern for mocking SSE stream payloads.
- [ ] Background orchestration — `Agent::spawn_background_worker()`
- [ ] `pluto-server` — `axum` API with SSE streaming endpoint

## Logging Improvements Backlog
- **Session-wide spans**: Wrap each *turn* in a span with `session_id`, `turn_id`, and `model`.
- **Tool execution spans**: Add a span logging args, latency, and errors for profiling.
- **Token usage structured logging**: Enables log parsers to aggregate usage.
- **`StreamEvent` structured logging**: Visibility into LLM behavior; easy spotting of unexpected tool calls.

## Path to v1.0 (Public Release)

To confidently announce Pluto on Reddit/HN without getting ridiculed for glaring vulnerabilities or terrible UX, the following criteria must be met:

### 1. Bulletproof Security
- [ ] **SecurityManager Implementation**: `AutoApprove`, `Ask`, and `Reject` state mechanics must be fully wired up.
- [ ] **Workspace Trust Boundary**: Implement the Merkle hash `combined_config_hash` verification for `pluto.toml` and `.pluto/` so cloning a malicious repo cannot hijack the agent.
- [ ] **Shell-less Bash Execution**: Ensure the `BashTool` parses arguments without passing through `sh -c` to eliminate injection vulnerabilities.

### 2. Multi-Platform Polyglot Support
- [ ] **Tree-sitter Expansion**: The `repomap` currently lacks support for non-Rust languages. Add `tree-sitter` definitions for TypeScript, Python, and Go so the agent is useful to web and data devs.

### 3. TUI & CLI Polish
- [ ] **Ratatui Dashboard**: Migrate from the basic `rustyline` REPL to a rich `ratatui` dashboard. Consume the `tokio::sync::broadcast` `AgentEvent` channel to render live tool-execution spinners, split-panes for logs vs chat, and interactive approval modals.
- [ ] **Multi-Tab Worktree UI**: Each tab spawns an independent `TabSession` (own `session_id`, `ExecutionContext`, `broadcast::Receiver<AgentEvent>`) backed by a `git worktree`. A `WorktreeManager` handles worktree create/destroy lifecycle. The `ratatui` event loop uses `tokio::select!` to multiplex terminal input and all tab event channels simultaneously. Tab switching routes keypresses only to the active agent.
- [ ] **Graceful Shutdown**: Implement `tokio::signal::ctrl_c()` so hitting `Ctrl+C` cleanly cancels tools without corrupting the DB or leaving dangling processes.
- [ ] **History & Recovery**: Add proper fallback error recovery if the LLM provider crashes mid-stream.
- [ ] **Binary Diet**: Trim bloated `tokio` features (remove `"full"`) and optimize `Cargo.toml` so `cargo install` is fast and lightweight.

### 4. Docs & Marketing
- [ ] **Showcase Repository**: Build an `examples/` directory demonstrating `Balanced` vs `Autonomous` modes via `pluto.toml`.
- [ ] **Terminal Recording**: Generate a high-quality `vhs` (charmbracelet) GIF for the `README.md` showing Pluto autonomously solving a bug and then pausing for user permission before executing tests.

## Future Ideas

- [ ] `RepoMapTool` — make repo map an on-demand tool instead of static system prompt.
- [ ] `pluto-cli` polish — `.pluto_history` file, graceful Ctrl+C, error recovery.
- [ ] Web UI frontend consuming the `pluto-server` SSE stream.
- [ ] **DAG YAML Orchestration**: Elevate the engine to parse a `pipeline.yaml` DAG graph, deterministically routing execution between specialized agents across a shared `SqliteStore` blackboard (a Rust-native declarative alternative to LangGraph).
