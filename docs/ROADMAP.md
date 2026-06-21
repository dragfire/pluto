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

## Future Ideas

- [ ] `RepoMapTool` — make repo map an on-demand tool instead of static system prompt.
- [ ] `pluto-cli` polish — `.pluto_history` file, graceful Ctrl+C, error recovery.
- [ ] Web UI frontend consuming the `pluto-server` SSE stream.
- [ ] Multi-agent orchestration (agents spawning sub-agents).
