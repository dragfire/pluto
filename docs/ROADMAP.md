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
- [x] `pluto-cli` TUI built on `crossterm`, with markdown rendered via `pulldown-cmark` into `Span`s/`Style` (superseded the originally planned `rustyline`/`termimad` REPL)
- [x] `max_iterations` guard in the agent loop
- [x] Rename project from `octree` to `pluto`
- [x] Serde derives on all domain types (`AgentState`, `ToolCall`, `Message`, `Role`)
- [x] Bash-based directory inspection (`ls`, `find`, or `rg --files`)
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

The TUI shipped on a **custom reducer/frame/renderer stack over `crossterm`**, not on `ratatui` —
`ratatui` is not a dependency of any crate here. The layered framing below survives because the
remaining sprints describe *features*, which are renderer-independent; the "Ratatui migration"
label did not survive contact with the implementation. See `pluto-cli/src/ui/ARCHITECTURE.md`.

- [x] **Sprint 1 — Core (Layer 0)**: Shipped, differently. `crossterm` for input, `tokio::select!`
      multiplexing keypresses against the `AgentEvent` channel, fully rendered output, and
      Escape cancellation and timed double-`Ctrl+C` exit (`ui/state.rs`). Rendering is Pluto's own `Frame`/`RenderLine`
      pipeline rather than `ratatui` widgets.
- [ ] **Sprint 2 — Sidebar (Layer 1)**: Add optional sidebar panel (`sidebar = true` in `pluto.toml`) with live tool tracker + token usage bars. Corresponds to Design B.
- [ ] **Sprint 3 — Conversation Style (Layer 2)**: Alternative message renderer with role labels and message blocks (`style = "conversation"`). Corresponds to Design C.
- [ ] **Sprint 4 — Multi-Tab Worktree (Layer 3)**: Tab bar + `TabSession` + `WorktreeManager`. Gated behind `tabs = true`. Requires `WorktreeManager` to land first. Corresponds to Design D.
- [ ] **History & Recovery**: Proper fallback error recovery if the LLM provider crashes mid-stream.
- [ ] **Binary Diet**: Trim bloated `tokio` features (remove `"full"`) and optimize `Cargo.toml`.

### 4. Docs & Marketing
- [ ] **Showcase Repository**: Build an `examples/` directory demonstrating `Balanced` vs `Autonomous` modes via `pluto.toml`.
- [ ] **Terminal Recording**: Generate a high-quality `vhs` (charmbracelet) GIF for the `README.md` showing Pluto autonomously solving a bug and then pausing for user permission before executing tests.

## Future Ideas

- [ ] `RepoMapTool` — make repo map an on-demand tool instead of static system prompt.
- [ ] `pluto-cli` polish — `.pluto_history` file, error recovery. (Graceful Escape cancellation is done; the
      cancellation path is being upgraded from "UI clears busy immediately" to an acknowledged
      `Busy -> Cancelling -> Idle` protocol — see `docs/plans/ARCHITECTURE_CODE_QUALITY_REVIEW.md`.)
- [ ] Web UI frontend consuming the `pluto-server` SSE stream.
- [ ] **DAG YAML Orchestration**: Elevate the engine to parse a `pipeline.yaml` DAG graph, deterministically routing execution between specialized agents across a shared `SqliteStore` blackboard (a Rust-native declarative alternative to LangGraph).
