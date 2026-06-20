# Logging Improvements

| Area | Current Pattern | Suggested Improvement | Rationale |
|------|----------------|---------------------|-----------|
| **Session-wide span** | Only `run_loop` has `#[tracing::instrument]` | Wrap each *turn* in a span with `session_id`, `turn_id`, and `model`. | Gives hierarchical view: session → turn → operations, making logs searchable by session. |
| **Tool execution** | `log_tool_preview` emits a basic debug line | Add a span: `tracing::info_span!("tool_execute", tool = %name, tool_id = %id)` logging `args`, `duration_ms`, and errors. | Correlates all tool-related logs under a single parent and records latency. |
| **Token usage** | Tokens summed locally and printed to stdout | Emit structured event: `tracing::info!(session_id = %session_id, turn = turn, input_tokens = in, output_tokens = out, "token usage")`. | Enables log parsers to aggregate usage without parsing stdout. |
| **LLM provider events** | Ad-hoc `debug!` calls in `stream` | Instrument `stream` method with `#[tracing::instrument(skip(self, history, tools), fields(model = %self.name()))]`. Log `StreamEvent::ToolCalls` as `info!(tool = %name, args = %args)`. | Visibility into LLM behavior; easy spotting of unexpected tool calls. |
| **Error handling** | `error!(error = %e, "...")` | Attach span with `session_id`, `turn_id`, unique `error_id`. Consider `tracing_error::ErrorLayer` for backtraces. | Improves debugging by tying related logs to the same error. |
| **Log filtering** | Hardcoded: `repomap=debug,pluto_engine=debug,pluto_cli=debug` | Configurable via `pluto.toml` or `--log-level` CLI flag that updates `EnvFilter`. | User control over verbosity without recompilation. |
| **Log format** | Default `fmt::layer` | JSON formatting for file layer (`.json()`) for machine-readability. | Structured logs easier to ingest into observability tools (ELK, Loki). |
| **Per-tool metrics** | No timing | Record `Instant::now()` at span start, log `duration_ms` at exit. | Performance profiling of slow tools (bash, large reads). |

## Implementation Priority

1. Session/turn span instrumentation
2. Tool execution spans with duration
3. Structured token usage events
4. JSON log formatting
5. Configurable log level
