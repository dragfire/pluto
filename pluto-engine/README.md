# pluto-engine

The core library behind [Pluto](../README.md): the agent loop, LLM providers,
the tool registry, and session persistence. It has no terminal dependency —
`pluto-cli` and `pluto-acp` are both consumers.

## What is in here

| Module | Role |
|---|---|
| `agent/` | `AgentRunner::run_loop()`, a single-task actor owning the state machine. `transition()` is a pure `(AgentState, Input) -> AgentState` function; each LLM call and each tool call in a batch gets its own `tokio::spawn` |
| `providers/` | The `LlmProvider` trait plus OpenAI-compatible, Google, OpenRouter, LM Studio, and OpenCode implementations. Each maps its own SSE format to a common `StreamEvent` |
| `tools/` | The `Tool` trait and `ToolRegistry`. `context.rs` holds `ExecutionContext` — workspace root, `ExecutionPolicy`, the read ledger — and is where path confinement lives |
| `store/` | Private trait plus a SQLite implementation persisting messages and `AgentState` |
| `history.rs` | Public session and history operations |
| `config.rs` | `EngineConfig` — the parsed `~/.pluto/config.toml` |
| `runtime.rs` | Wires providers, tools, policy, and the runner together |

## Design notes

Provider wire formats stay private to their adapter. `EndpointConfig` describes
*where* to reach an OpenAI-compatible API and *which* credential opens it; it is
deliberately not named after any one vendor, because lmstudio, opencode, and
every custom endpoint deserialize into the same shape.

Path confinement is enforced in `tools/context.rs`, not in individual tools.
Existing paths are canonicalized before access, write targets canonicalize
their nearest existing ancestor, and mutation targets are revalidated
immediately before persistence.

Errors are `thiserror` enums — this is a library. Context is attached at the
boundary that still has the path, the id, or the config key.

## Tests

```bash
cargo test -p pluto-engine
```

## License

MIT OR Apache-2.0, at your option. See the [workspace README](../README.md).
