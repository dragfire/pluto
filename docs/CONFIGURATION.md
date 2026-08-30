# Configuration

Pluto reads `~/.pluto/config.toml`. A missing file is created on first launch
with an agent and no provider — naming a provider it does not configure is what
used to open every clean install on `unknown provider`.

## Providers and models

A `[providers.<name>]` section is an **endpoint**: where to reach an
OpenAI-compatible API and the credential that opens it. A `[models.<id>]` entry
is a **model**: which endpoint serves it and what to call it there. One endpoint
serves many models, and the model id is what `default_model` selects.

```toml
default_model = "openrouter/anthropic/claude-sonnet-4.5"

[providers.openrouter]
model = ""                  # empty: the models come from [models.*] or a synced catalog
base_url = "https://openrouter.ai/api/v1"

[models."local/small"]      # a hand-written entry
provider = "lmstudio"
model = "local-small"
max_context_size = 123456
```

Three providers are built in and know their own base URL and credential
variable: `openrouter` and `opencode` (both need a key and sync their model
catalogs), and `lmstudio` (a local server, no key). LM Studio models still
belong under `[models.*]` because its local catalog does not provide the
capability metadata Pluto needs for agent models.
Any other name is a custom endpoint and must carry its own `base_url`, plus
`api_key_env` naming the variable holding its key.

**Credentials are never written to this file.** `/provider add` stores them in
`~/.pluto/credentials.toml`; a key may also come from the environment, which
outranks the stored one so a shell export can override for a single run.

### Setting one up

`/provider add` inside Pluto, or `pluto providers add <name>` outside it, checks
the credential before storing anything, writes the section, and syncs a catalog
where the provider offers one. The in-session flow rebuilds the provider
registry immediately — no restart. `pluto providers add` does end in a separate
process, so start Pluto afterwards.

A session that cannot answer a prompt says so and opens the remedy: the provider
form when nothing is configured, the model picker when providers work and
nothing is selected. Choosing a model **saves** it as the new default, so the
picker does not reopen on every launch; `Alt+S` applies the highlighted model
for this session only, leaving `config.toml` untouched.

A `[providers.*]` section that cannot be built — a missing `base_url`, an
unresolvable credential — costs one warning line, not the session. The providers
that do work stay usable, and a model whose provider failed is left out of the
picker rather than offered as a choice every switch would reject.

## Context and compaction

Pluto reports the active model's resolved context window in the status line. A configured `[ui] context_limit` overrides catalog metadata and remains authoritative after model switches.

Conversation compaction is global and defaults to automatic:

```toml
[context]
compaction = "auto" # "auto" or "off"
```

Automatic mode reserves the model's advertised maximum output, tokenizer safety headroom, the system message, and enabled tool schemas before sizing durable conversation history. `/compact auto|off` changes the next provider request and persists the setting.

With `compaction = "off"`, Pluto sends complete durable history and does not silently retry an oversized request with trimming. An agent's explicit `max_history_bytes` remains authoritative in either mode.
