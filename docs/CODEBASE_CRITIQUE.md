# Codebase Critique: Pluto

## Architecture Overview

You've built a Rust-based AI coding agent with a REPL interface. The architecture is cleanly separated into three crates: `pluto-cli` (REPL), `pluto-engine` (core agent logic), and `repomap` (AST-based codebase summarization). The agent follows a state machine pattern and supports multiple LLM providers.

## What's Good

1. **Clean separation of concerns.** The three-crate structure is well-reasoned. `pluto-engine` is the core, `pluto-cli` is just a presentation layer, and `repomap` is an independent utility.

2. **Sandboxing.** The `ExecutionContext::resolve_sandboxed()` implementation is thoughtful — it canonicalizes paths, handles symlinks, resolves `..`, and validates workspace boundaries. The fallback for non-existent files (canonicalizing the parent) is a nice touch.

3. **Tool trait design.** Using `Arc<dyn Tool>` with a `Registry` pattern is idiomatic Rust for this kind of plugin system.

4. **Streaming support.** The `StreamEvent` enum and async streaming from OpenRouter is well-structured.

5. **Bash tool has defense in depth.** Command blacklist + `env_clear()` + timeout + working directory confinement. For a local dev tool, this is reasonable.

## Issues and Concerns

### 1. Security: Bash tool is not actually sandboxed [DONE]
**Status:** DONE. A comprehensive `SecurityManager` architecture has been designed and documented in `ARCHITECTURE_PERMISSIONS.md`, removing shell execution for auto-approved commands via direct `Command::new` spawning, and introducing Workspace Trust Boundaries.

### 2. Error handling: Silent swallowing
In `agent.rs` stream processing: `Err(e) => {}` silently ignores stream errors. This means network errors, deserialization failures, and provider errors during streaming are completely invisible. At minimum, emit `AgentEvent::Error(e)`.

### 3. XML tool call parsing is a hack with no validation [DONE]
**Status:** DONE. Manual string-matching hack was removed entirely when we transitioned to the `OpenAiCompatibleProvider` JSON tool streaming pipeline.

### 4. Google provider is incomplete
`GoogleProvider::stream()` is `unimplemented!()`. This will panic at runtime if the Google provider is selected and streaming is used. The `send_messages()` also ignores the `tools` parameter entirely — so tool calling doesn't work with Gemini.

### 5. SqliteStore uses `FromRow` with `Json` wrapper but `Message` derives `FromRow` directly
In `store/mod.rs` `Message` has `#[sqlx(json)]`. But in `sqlite.rs`, you manually bind with `Json(&msg.role)`. Pick one approach. Consistency with compile-time checked `sqlx` queries is needed.

### 6. `MockDb` uses `Mutex` in async context [DONE]
**Status:** DONE. Swapped completely to an in-memory ephemeral `sqlite::memory:` backend for testing, completely removing the deadlocking `std::sync::Mutex` MockDb.

### 7. No input validation on tool arguments
Tool arguments are deserialized from JSON with `serde_json::from_str`, but there's no validation beyond type correctness. For example, `write_file` will happily write arbitrary content to any path within the workspace — including overwriting `pluto.toml`, `.env`, or the database file. Consider whether the agent should have a denylist for critical files.

### 8. `repomap` only supports Rust
`get_parser()` only handles `.rs` files. For a general-purpose coding agent, you'll need parsers for at least Python, TypeScript, Go, etc.

### 9. `add_repomap` is commented out in `main.rs`
The agent currently operates without any codebase context. It's flying blind.

### 10. REPL uses blocking I/O mixed with async [DONE]
**Status:** DONE. The CLI uses `tokio::io::stdin()` now instead of blocking standard input.

### 11. No graceful shutdown or error propagation
The REPL loop doesn't handle `Ctrl+C` gracefully, and errors from `step_agent` are printed but don't reset the agent state. If the agent enters `ExecutingTool` and fails, it stays in that state forever.

### 12. Dependencies are overly permissive
`tokio = { version = "1.52.3", features = ["full"] }` pulls in everything.

### 13. No rate limiting or retry logic
The OpenRouter provider makes raw HTTP requests with no retry, backoff, or rate limiting. A single network hiccup kills the agent turn.

## Structural Suggestions

1. **Separate the REPL transport from the agent loop.** [DONE]
2. **Add a proper state recovery mechanism.**
3. **Consider using `tracing` spans for agent turns.** [DONE - Tracing init is complete, though more spans can be added].
4. **The `ReasoningChunk` variant is defined but never emitted.**
