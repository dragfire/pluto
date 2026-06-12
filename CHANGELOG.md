# Changelog

All notable changes to the Pluto project.

## 2026-06-11

### docs: add ROADMAP.md
- Added `ROADMAP.md` documenting completed work, in-progress items, upcoming tasks, and future ideas.

### chore: rename project from octree to pluto
- Renamed the project and all workspace members from `octree` to `pluto`.

### feat(tools): add WriteFileTool, BashTool, and ExecutionContext sandbox
- Introduced `WriteFileTool` for creating/overwriting files.
- Introduced `BashTool` for executing shell commands with output truncation.
- Added `ExecutionContext` with `resolve_sandboxed()` to enforce workspace path boundaries.

### feat(config): switch engine to TOML configuration
- Replaced previous configuration with a `pluto.toml` file.
- Added `EngineConfig`, `AgentConfig`, `ProvidersConfig`, and `ToolsConfig` structs with serde deserialization.

### feat(agent): implement parallel tool execution and schemas
- Added parallel tool execution via `futures::join_all`.
- Introduced OpenAI-compliant JSON tool schemas and descriptions.
- Added `tool_call_id` correlation in message history.

### feat(providers): first live LLM response via OpenRouter
- Implemented `OpenRouterProvider` with typed API parsing using serde structs.
- Added support for structured `ToolCall` responses.

### feat(providers): wire up real Gemini API via reqwest
- Implemented `GoogleProvider` for the Gemini API.
- Integrated `reqwest` for HTTP communication.

### refactor(engine): domain-driven redesign and tracing
- Redesigned the engine with a domain-driven architecture.
- Added `tracing` instrumentation throughout the codebase.
- Established the core module structure: `agent`, `config`, `providers`, `registry`, `store`, `tools`.
