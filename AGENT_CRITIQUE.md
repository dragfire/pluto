# Agent Critique

## Overall Impression

This is a well-structured, clean agent loop implementation. The state machine design is solid, the separation of concerns is good, and the use of channels for events is idiomatic. There are, however, several areas worth improving.

---

## What's Good

1. **State machine pattern** — The `AgentState` enum cleanly models the lifecycle (`AwaitingUser → Thinking → ExecutingTool → Finished`). This is easy to reason about and extend.

2. **Event-driven output** — Using a `tokio::sync::mpsc::Sender<AgentEvent>` for streaming events decouples the agent logic from the consumer (CLI, API, etc.). Nice.

3. **Tracing integration** — Good use of `tracing::info_span!` for tool execution and `#[tracing::instrument]` on `run_loop`. This makes debugging much easier.

4. **Max iteration guard** — The `MAX_ITERATIONS = 80` limit prevents runaway loops. Essential for production.

5. **Preview formatting** — `format_preview` is a thoughtful touch for keeping logs readable.

---

## Issues & Suggestions

### 1. Silent error swallowing with `let _ =`

```rust
let _ = self.emit(AgentEvent::StreamUsage { ... }).await;
let _ = self.emit(AgentEvent::ToolStarted { ... }).await;
let _ = self.emit(AgentEvent::ToolResult { ... }).await;
```

This silently drops send errors. If the receiver is dropped (e.g., client disconnects), the agent will keep running with no indication. At minimum, log these failures. Better yet, propagate them or handle the disconnected case explicitly.

### 2. `Agent::emit` logs but doesn't handle backpressure

The `event_tx` channel is unbounded (implied by the usage). If the consumer is slow, this will grow without bound. Consider using a bounded channel and handling the `SendError` case.

### 3. No `ReasoningChunk` handling in the stream

The `AgentEvent` enum has a `ReasoningChunk` variant, but the stream processing in `step_agent` never emits it. If the provider supports reasoning/thinking output, it's being silently dropped. Either handle it or remove the variant.

### 4. `pending_tool_calls` accumulation is fragile

```rust
StreamEvent::ToolCalls(mut calls) => {
    pending_tool_calls
        .get_or_insert_with(Vec::new)
        .append(&mut calls);
}
```

This accumulates tool calls across all stream chunks, which is correct. However, there's no validation or deduplication. If a buggy provider sends duplicate tool calls, they'll all be executed. Consider at least logging a warning if the same `call.id` appears twice.

### 5. Tool execution is sequential

```rust
for call in &calls {
    let output = async { ... }.instrument(span).await;
    // ...
}
```

Tool calls are executed one at a time. If you have independent tools (e.g., `read_file` + `search_web`), this is unnecessarily slow. Consider using `futures::future::join_all` for independent calls, or at least document why sequential execution is intentional.

### 6. No tool execution timeout

There's no timeout on `self.tools.execute_call(...)`. A misbehaving tool (e.g., one that hangs on I/O) will block the entire agent loop indefinitely. Consider wrapping with `tokio::time::timeout`.

### 7. `stop_reason` is ignored

```rust
StreamEvent::Done { stop_reason: _, usage } => { ... }
```

The `stop_reason` is discarded. This could be useful for distinguishing between `stop`, `length`, `tool_calls`, etc. At minimum, log it. It could also inform whether to transition to `ExecutingTool` or `Finished`.

### 8. `active_provider_id` is a `String`, not validated at startup

If the provider ID doesn't exist in the registry, you get a `.expect("Active provider not found in registry")` panic. This should be validated at construction time or return a proper error instead of panicking.

### 9. No cancellation support

There's no `tokio_util::sync::CancellationToken` or similar mechanism to gracefully stop the loop from outside. The only way to stop is to drop the event receiver (which causes errors) or wait for `Finished`/`AwaitingUser`.

### 10. `format_preview` edge case

```rust
fn format_preview(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    match lines.len() {
        ..2 => lines.first()...
```

The `..2` pattern matches 0 and 1 lines. For 0 lines (empty output), this returns an empty string — fine. But the `n - 2` calculation for the "hidden lines" count could be confusing. Consider adding a comment or using `saturating_sub`.

---

## Minor Style Notes

- Consider deriving `Eq` on `AgentState` where possible (though `AgentEvent` can't due to `String`).
- `accumulated_text` could be a `Vec<String>` joined at the end, avoiding repeated reallocation for large responses.
- The `step_agent` method is doing a lot — the `Thinking` arm is ~40 lines. Consider extracting the stream processing into a helper method.

---

## Summary

| Aspect | Rating |
|---|---|
| Correctness | Good, but edge cases around errors/timeouts |
| Architecture | Clean state machine, good separation |
| Error Handling | Too many silent `let _ =` drops |
| Performance | Sequential tool execution, no backpressure |
| Observability | Good tracing, but missing some signals |
| Extensibility | Easy to add new states/events |

The foundation is solid. The main areas to harden are **error propagation**, **timeouts**, and **concurrency for tool execution**.
