# Pluto Roadmap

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

## In Progress

- [ ] Streaming architecture — refactor `LlmProvider` to return a token stream instead of blocking on the full response

## Up Next

- [ ] `AgentEvent` enum and `tokio::sync::broadcast` event bus
- [ ] `SqliteStore` — replace `MockDb` with `sqlx` + SQLite persistence
- [ ] Background orchestration — `Agent::spawn_background_worker()`
- [ ] `AwaitingToolConfirmation` state for human-in-the-loop tool approval
- [ ] `pluto-server` — `axum` API with SSE streaming endpoint

## Future Ideas

- [ ] `RepoMapTool` — make repo map an on-demand tool instead of static system prompt. Should be able to query a directory and produce map of that directory (agent scoped). Limit token budget (12... more files of exceeded limit). Plan what happens when directory map exceeds token budget.
- [ ] `pluto-cli` polish — `.pluto_history` file, graceful Ctrl+C, error recovery
- [ ] Tool permission profiles in config (safe / standard / full)
- [ ] Web UI frontend consuming the `pluto-server` SSE stream
- [ ] Multi-agent orchestration (agents spawning sub-agents)
