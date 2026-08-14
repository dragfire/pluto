# Configuration

## Context and compaction

Pluto reports the active model's resolved context window in the status line. A configured `[ui] context_limit` overrides catalog metadata and remains authoritative after model switches.

Conversation compaction is global and defaults to automatic:

```toml
[context]
compaction = "auto" # "auto" or "off"
```

Automatic mode reserves the model's advertised maximum output, tokenizer safety headroom, the system message, and enabled tool schemas before sizing durable conversation history. `/compact auto|off` changes the next provider request and persists the setting.

With `compaction = "off"`, Pluto sends complete durable history and does not silently retry an oversized request with trimming. An agent's explicit `max_history_bytes` remains authoritative in either mode.
