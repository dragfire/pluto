# Configuration

Pluto reads `~/.pluto/config.toml`. A missing file is created on first launch
as a fully commented template — every section is introduced, and commented-out
keys carry the code's default value unless labelled "example", so uncommenting
an unlabelled key is never a behavior change by itself. `pluto config default`
prints that template at any time, for example to adopt it in an existing
install:

```sh
pluto config default > ~/.pluto/config.toml.new   # then merge by hand
```

Edits survive the TUI: picking a model, theme, or layout rewrites only the key
it owns and preserves your comments and key order.

A `pluto.toml` in the working directory is from an older layout and is never
loaded or imported automatically — a file a repository ships must not be able
to set your approval policy, sandbox, or provider endpoints. `pluto config
migrate` prints what such a file would grant, and imports it with `--yes`.

Everything in the file is optional; this document is the reference for what
the template summarizes.

## Terminal status

The TUI reports its state using OSC 7501 when stdout is a terminal.
Supporting terminals can show idle, working, approval, setup, completion, and failure.
Reports contain only fixed messages. User and model text is never sent.
Reports are cleared on exit. Other terminals ignore them. There is no setting.
`pluto run` and `pluto acp` do not send these reports.

## Providers and models

A `[providers.<name>]` section is an **endpoint**: where to reach an
OpenAI-compatible API and the credential that opens it. A `[models.<id>]` entry
is a **model**: which endpoint serves it and what to call it there. One endpoint
serves many models, and the model id is what `default_model` selects.

```toml
default_model = "openrouter/anthropic/claude-sonnet-4.5"

[providers.openrouter]
model = ""                  # empty: the models come from [models.*] or models.toml
base_url = "https://openrouter.ai/api/v1"

[models."local/small"]      # a hand-written entry
provider = "lmstudio"
model = "local-small"
max_context_size = 123456
```

Four providers are built in and know their own base URL and credential
variable: `openrouter`, `opencode` (OpenCode Zen), and `opencode-go` (OpenCode
Go; all need a key and expose model catalogs), and `lmstudio` (a local server,
no key). OpenCode Go uses its own subscription endpoint and `OPENCODE_GO_API_KEY`;
OpenCode Zen continues to use `OPENCODE_API_KEY`. LM Studio discovery uses
its compatible `/v1/models` endpoint and optionally enriches exact entries
from `/api/v1/models`; an unavailable native endpoint does not remove valid
compatible results. Any other name is a custom OpenAI-compatible endpoint and
must carry its own `base_url`, plus `api_key_env` naming the variable holding
its key. A custom endpoint may set `metadata_provider` to an exact models.dev
provider id; Pluto never guesses one from a model name or URL.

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

### `[providers.<name>.extra_body]` — extra request fields

A table merged into the top level of every chat-completions request sent to that
endpoint. It is provider-neutral — every endpoint, built-in or custom, takes the
same table — and what a key means is up to the service receiving it. The case it
exists for is OpenRouter's provider routing, which lets you exclude an upstream
that keeps failing:

```toml
[providers.openrouter.extra_body]
provider = { ignore = ["OpenInference"], allow_fallbacks = true }
```

Keys Pluto controls cannot be set here: `model`, `messages`, `stream`,
`stream_options`, `tools`, `tool_choice`, `parallel_tool_calls`, `reasoning`,
`reasoning_effort`, and `max_tokens`. Pluto adds `max_tokens` only to summary
requests, but it is reserved in every `extra_body` table. A table that names
any reserved key makes that **one endpoint** unusable, with a warning that lists
every offending key; the other endpoints still load. They are rejected rather
than ignored so a setting never appears to apply and silently not.

The table is free-form data and is not treated as a credential: it is sent as
written, and Pluto's own logs and debug output show its key names but never its
values. Do not put a secret in it unless the service requires one in the body.

Applies to `pluto run` as well when the model resolves through a configured
endpoint. A direct `--base-url` run has no section to read it from.

## Context and compaction

The context status-line segment reports the latest provider-reported main
request input tokens against the full context window, for example `53.1k/1.05M`.
It uses the resolved startup or model-switch window until a request snapshot is
available; if that snapshot explicitly has no context window, it shows `?`.
The meter does not show byte demand or the reservation-adjusted occupancy cap.
A configured `[ui] context_limit` supplies the full model-window override used
during request sizing. `/context` shows the exact sizing inputs and active
history demand from the latest request. Before a request has been assembled for
the current model, it says that no snapshot is available; switching models
clears the previous model's occupancy and snapshot.

Conversation compaction is global and defaults to summarization:

```toml
[context]
compaction = "summarize" # "summarize", "trim", or "off"
```

Summarize mode may create a model-generated checkpoint when active history
reaches its soft threshold. Before sending the summary request, Pluto estimates
the most that boundary could reclaim after keeping pinned prompts, a
minimum-size summary, and the tail; it skips a request when that upper bound is
below the required reclaim. The checkpoint is stored alongside durable history
and is used in the active request view; it does not delete the original
transcript.
Summary usage counts toward session spend but does not replace the main request
occupancy in the meter. Provider and validation failures back off until history
grows; three consecutive failures of those kinds disable summarization for the
session. A valid checkpoint that provides too little relief does not count as
a failure: it remains eligible after the base history-growth gap. Fallback
trimming preserves the active checkpoint and pinned prompts in the request.
Failures and trim outcomes are reported in the transcript. Cancellation during
summary ends the turn without sending another provider request. Each summary
request also has an overall deadline of three times `max_model_silence_secs`,
even if provider events continue to arrive; that timeout follows the provider
failure and trim path. The per-event silence watchdog remains in effect.

Trim mode skips summary requests and applies the byte budget directly. `auto`
is accepted as a legacy spelling for `trim`; it does not request a summary.
`/compact summarize|trim|off` changes the mode for the next provider request
and persists it. An agent's explicit `max_history_bytes` remains authoritative
in every mode. Off disables future summary attempts and the automatic
window-derived budget and fallback trim. A checkpoint already written remains
in the active request view; Off does not expand it back into the archived
messages. An explicit agent byte cap still applies, while an unbounded request
is left for the provider to reject if it exceeds the model's window.

Automatic sizing reserves output and safety headroom before budgeting active
history, and accounts for the system prompt, enabled tool schemas, and plan
text as request overhead. Trimming holds back plan room in steps of up to
4 KiB, so it can start that much below the reported history budget and an
ordinary plan edit does not rewrite the trimmed history.

A request whose estimated size cannot fit the model window fails with an
`invalid agent configuration` error before any provider call. An automatic
budget fails when less than 4 KiB would remain for history. An explicit
`max_history_bytes` fails in that case too, and when it exceeds the estimated
cap (the automatic budget for the same request); it is never reduced to fit.
The same check, without a plan, rejects a `/model` or `/agent` switch, leaving
the current selection in place. If the current selection does not fit either,
the switch is allowed, so you can change the agent and model one after the
other. A subagent that does not fit fails on its own.

At startup the TUI and `pluto acp` still open an oversized selection and show a
warning; prompts are refused until it fits. In the TUI, change it with `/model`
or `/agent`. ACP has no in-session model switch, so change the configuration
and restart. `pluto run` exits with the error instead. With compaction `off`,
automatic budgets are not checked; explicit ones still are. The sizes are estimates at three bytes per
token. To fix the error, use a larger-window model, correct
`[ui] context_limit`, lower or remove `max_history_bytes`, or shorten the
agent's prompt, tool list, or plan. With all tools, the built-in `build` agent
needs a window of roughly 16K tokens.

`/context` reports the engine's actual budget and
pre-trim active demand, total retained original durable-history bytes
(including the active tail), and any active summary checkpoint. Its
bytes-per-token figure is the fixed conservative estimator; adaptive
calibration is deferred. The `context` status-line segment shows main-request
token occupancy against the full context window. `/context` separately shows
pre-trim byte demand, effective budget, overhead, and the compaction threshold.
It is a transcript command and can be used while a turn is running without
releasing the busy state.

### Prompt cache figures

`/context` ends with what the provider reported about its prompt cache:

- `Prompt cache: 40% of 200 input tokens (80 cached)` is total cached input
  over total input, weighted by tokens. Cache writes are appended when the
  provider reports any.
- `coverage` appears when some requests did not report a cached count. Those
  requests are left out of the rate and the totals.
- `last request` shows the latest request alone, which exposes a recent drop
  that the total hides. It is omitted when that request reported no count.
- `not reported by the provider` means no request carried a count. It does not
  mean nothing was cached. A reported 0 shows as `0%`.

Only the root agent's finished model requests count. Subagent, summarization,
and other auxiliary requests do not, and neither do failed, retried, or
cancelled ones. The figures survive `/model` and `/agent` switches. They are not
saved: they cover this process's view of the session, and start again after
`/resume`, a new session, or a restart.

The provider decides what is cached, how long it stays cached, and what it
costs. Pluto only reports it.

## Top-level keys

| Key | Values | Default |
|---|---|---|
| `default_model` | a `[models.*]` id, `"<provider>/<model>"` | unset (model picker opens) |
| `default_reasoning_effort` | `minimal`, `low`, `medium`, `high`, `xhigh`, `max` | unset (provider default) |
| `log_level` | e.g. `info`, `debug`, `trace` | `pluto=info` |

Logs go to the platform data directory, rotate daily, and the last seven days
are kept. They record lifecycle metadata — provider, model, sizes, finish
reasons — and not conversation content. A model request that fails is logged at
`error` with the session, provider, model and number of attempts, and each retry
at `warn`; both carry an error kind and metadata only — provider, HTTP status,
timeout phase, byte counts — not the provider's message or the request URL,
which can quote a response body or carry a credential. The same holds at
`debug` and `trace`: error and retry event text is logged by length only, and a
request is logged by its origin (`scheme://host:port`), never the full
`base_url`. A failing web-search provider is logged the same way, by error kind
and class, never the request URL: a keyless provider's URL holds the model's
search query. A missing search credential still names the variable. The
warning for a tool call whose arguments cannot be parsed likewise logs the error
kind and length, not the rejected value. Setting `PLUTO_LOG_PAYLOADS` adds that message, along with tool
arguments, reasoning, response chunks and provider error bodies to the log:
useful when reporting a bug, and a second copy of your conversation and your
source while it is set.

## `[agent]`

`active` names the agent to start on (default `"build"`); `active_provider` is
the provider used before any model is chosen — empty means "nothing chosen
yet" and opens the first-run setup. Both are maintained by the TUI; hand-edits
are fine.

## `[models.*]` fields

Beyond `provider` and `model` (both required for a hand-written entry):

| Key | Values | Default |
|---|---|---|
| `max_context_size` | tokens | provider/catalog metadata |
| `max_output_size` | tokens | provider/catalog metadata |
| `capabilities` | any of `image_in`, `video_in`, `audio_in`, `thinking`, `always_thinking`, `tool_use` | `[]` |
| `support_efforts` | reasoning-effort names | `[]` |
| `display_name` | picker label | the model id |
| `supports_tools` | boolean | unknown; `true` explicitly enables agent tools |
| `reasoning_style` | `none`, `nested`, `flat` | `none` |
| `reasoning_key` | provider-specific payload key | unset |

## `[model_catalog]`

Discovery is availability information from the configured provider endpoint.
The machine-owned `~/.pluto/models.toml` cache is updated by `pluto models sync`,
startup checks, picker refreshes, and provider setup. `[models.*]` remains the
hand-written override layer and is merged field by field over the cache.

| Key | Values | Default |
|---|---|---|
| `auto_refresh` | boolean | `true` |
| `metadata_enrichment` | boolean | `true` |

Hosted and custom catalogs become stale after 24 hours; LM Studio catalogs
become stale after 60 seconds. Automatic failures wait five minutes before
retrying. `Ctrl+R` in the picker and `/model refresh [provider]` always force a
refresh. `Ctrl+R` targets the current provider filter; “All” targets every
configured provider. `/model refresh <provider>` and
`pluto models sync --provider <provider>` target one endpoint. Provider freshness
and the 24-hour models.dev cache freshness are tracked separately.

Checks run at startup and picker opening, without recurring polling. Cached rows
appear immediately; closing the picker does not cancel refresh. Results become
selectable in the current session after the active turn finishes. Refresh never
changes the active model or saved default. CLI sync saves successful providers
and exits nonzero if any requested provider fails.

Unknown tool support keeps a model visible but prevents agent selection until
the matching `[models.<id>]` entry explicitly sets `supports_tools = true`.
Explicit `false` remains incompatible. Discovery failures retain cached rows
and report the reason.

## `[theme]`

`name` selects a built-in theme (default `"ember-dark"`; ships with ember,
catppuccin, gruvbox, kanagawa and solarized variants, each in a dark and a
light form). `file` points at a custom theme JSON, resolved relative to the
config file, and wins over `name`. Choosing a theme in the TUI writes `name`
and clears `file`.

The session header draws its wordmark with box-drawing glyphs. Pass `--ascii`
at launch for terminals that cannot render them; the lettering keeps the same
shape and width. This is the only glyph option — the mark itself is not
configurable.

## `[ui]`

| Key | Values | Default |
|---|---|---|
| `layout` | `transcript`, `zen` | `transcript` |
| `activity_detail` | `compact`, `verbose` | `compact` |
| `statusline` / `statusline_order` | indicator names (`agent`, `layout`, `context`, `input`, `output`, `model`, `approval`, `subagents`) | all eight shown, in that order |
| `resize_reflow_max_rows` | rows replayed after a resize; `0` = unlimited | `10000` |
| `context_limit` | tokens; overrides the model context window for request sizing | catalog metadata |
| `experiments` | opt-in experiment labels | `[]`; unknown labels warn and are ignored |

The `subagents` indicator shows the `Alt+a` list shortcut alongside the
occupied child count. While slots are occupied, the indicator stays visible in
Zen and when omitted from `statusline`. When idle, a visible indicator shows
the conversation count, including finished children. `statusline_order`
controls the indicator's position.

## `[access]`

What the filesystem tools may read outside the workspace without asking, and
whether they may ask for more:

| Key | Values | Default |
|---|---|---|
| `extra_read_roots` | directory paths | `[]` |
| `dependency_caches` | `"cargo_registry"` (`~/.cargo/registry/src`) | `[]` |
| `enabled_external_approvals` | `true`, `false` | `true` |

Extra roots and dependency caches are **read-only**: `read_file`,
`list_directory`, and `search_files` accept paths in them, and `write_file` and
`edit_file` treat them as outside the workspace. These keys do not change what
`bash` can reach.

With `enabled_external_approvals = true`, the TUI and ACP sessions ask before a
filesystem tool touches any other file outside the workspace, also with
`--yolo` or `approval = "auto_approve"`. With `false`, the tools refuse such a
path and nobody is asked. `pluto run` never asks and always refuses, whatever
this key says. What an answer covers is in
[TOOLS.md](TOOLS.md#files-outside-the-workspace).

A relative `extra_read_roots` entry resolves against the workspace. `~` is not
expanded. Protected roots (`~/.pluto` and `~/.visor`) always win: an entry
inside one is refused, and the filesystem tools refuse their contents even when
an allowed root contains them.

An entry that does not resolve, is not a directory, lies inside a protected
root, or names an unknown cache is skipped with a warning. The valid entries
still apply. An unknown key in `[access]` is a configuration error.

## `[instructions]`

Pluto adds `AGENTS.md` files to the system message as project conventions. It
looks for `AGENTS.md` only: a **`CLAUDE.md` is never used on its own**, not even
when `AGENTS.md` is missing, empty, or too large. If your text lives in
`CLAUDE.md`, make `AGENTS.md` a symlink to it in the same directory.

Files are added in this order:

1. `~/.pluto/AGENTS.md`.
2. From the root of the workspace's git repository down to the workspace's
   parent, the `AGENTS.md` in each directory. The repository root is the nearest
   directory holding a `.git` entry. Outside a repository no parent file is
   read, and nothing above your home directory is read.
3. The workspace's `AGENTS.md`.
4. The `AGENTS.md` in each extra read root. Dependency caches are not sources.

Other `AGENTS.md` files below the workspace and the extra roots are **nested**
files. The system message lists them by path only. The search honors
`.gitignore` (inside a git repository) and `.ignore`, but not your global
gitignore. It skips hidden entries, `.git`, `node_modules`, `target`, protected
roots, and dependency caches, and does not follow directory symlinks.

When `read_file`, `write_file`, or `edit_file` succeeds on a file, Pluto appends
the nested files that govern it to the result the model reads: each one from
below its root down to the file's directory, outermost first. Listing,
searching, `bash`, and failed calls attach nothing.

- Only files the startup search found are attached, whether or not the list had
  room to name them. A file created later is not. Its text is read when it is
  attached, with the same checks as at startup.
- A file is attached once, and again after the result that carried it is trimmed
  or compacted away. Reading it whole with `read_file` counts. Each subagent
  keeps its own record, and a resumed session starts with an empty one.
- One result carries at most `max_file_bytes` of attached text. A file that does
  not fit is named, and the model is told to read it. A file that fails a check
  is named once, without content, and logged. The call still succeeds.
- The terminal UI and ACP show the tool's own output, not the attached text.

| Key | Meaning | Default |
|---|---|---|
| `max_file_bytes` | bytes used from one file, and attached to one tool result | `65536` (64 KiB) |
| `max_total_bytes` | all injected files, as formatted | `131072` (128 KiB) |
| `max_nested_files` | paths in the nested list | `500` |
| `max_manifest_bytes` | size of the nested list; 256 bytes are kept for its summary | `65536` (64 KiB) |
| `max_walk_entries` | directory entries searched for nested files, across all roots | `20000` |

A file longer than `max_file_bytes` is **cut**: its beginning is used, ending
at the last complete line within the limit, or at a character boundary when the
first line alone is longer. A marker after the text tells the model the file was
cut and how many bytes it sees. Pluto reads at most the limit plus one byte, and
checks UTF-8 on the kept part only.

A file that does not fit in what is left of `max_total_bytes` is left out whole;
later files that still fit are added. A file is also skipped when it is not a
regular file, is not valid UTF-8, resolves outside its own directory or into a
protected root, or cannot be read. Each cut or skipped file is a startup
warning and never stops Pluto. An empty or whitespace-only file is skipped
silently.

The files in the system message are read once, when the session's runtime is
built. Edits to them take effect after `/resume` or a restart. Instructions
count against the model's context window like the rest of the system message.

Repository instructions never grant permissions or disable approvals. Reading
them does not widen what the filesystem tools may access. A zero value or an
unknown key in `[instructions]` is a configuration error.

## Skills

A skill is instructions for one kind of task. The model sees each skill's name
and description in every request, and reads the rest only when it loads the
skill. There is no config section.

A skill is a directory holding a `SKILL.md`: a YAML block between two `---`
lines, then the instructions. For example,
`<workspace>/.agents/skills/release-notes/SKILL.md`:

```markdown
---
description: Write release notes for this project. Use when asked for a changelog.
---
Run `scripts/changes.sh` and group the commits by crate.
Follow the style in `style.md`.
```

`scripts/changes.sh` and `style.md` sit beside `SKILL.md`. Only direct children
of these directories are searched. When two skills share a name, the earlier row
wins:

| Order | Directory |
|---|---|
| 1–3 | `<workspace>/.pluto/skills`, `.agents/skills`, `.claude/skills` |
| 4–6 | the same three in each extra read root: all `.pluto`, then all `.agents`, then all `.claude`, roots in path order |
| 7 | `~/.pluto/skills` |
| 8–9 | `~/.agents/skills`, `~/.claude/skills` |

Dependency caches are not sources, and a missing directory is ignored. A
shadowed skill is reported with both paths. One skill reached by two routes is
not a duplicate.

| Frontmatter key | Rule |
|---|---|
| `name` | 1 to 64 of `a-z`, `0-9`, `-`, with no leading, trailing, or doubled hyphen. Defaults to the directory name, and may differ from it |
| `description` | required text, at most 1024 bytes |
| `allowed-tools` | a string or a list of strings. It grants nothing and is not used |
| `disable-model-invocation` | `true` leaves the skill out without a warning. It still holds its name |

Other keys, `license` and `metadata` among them, are ignored. The text after the
block must not be empty. `SKILL.md` must be UTF-8; a byte order mark and CRLF
line endings are accepted.

A skill directory may be a link, but only to a place inside its own source
directory or to a skill in another directory of the table. `SKILL.md` must
resolve inside the skill directory. A project's `skills` directory must resolve
inside that project; the ones in your home directory may link anywhere. Nothing
that resolves into a protected root is read, except under `~/.pluto/skills`.

| Limit | Value |
|---|---|
| `SKILL.md` | 128 KiB |
| frontmatter block | 16 KiB |
| entries searched in one source directory | 1000 |
| skills | 256 |
| instruction text of all skills together | 4 MiB |
| entries walked to list one skill's files | 2000 |
| files listed for one skill | 200, in at most 32 KiB |

A skill that breaks a rule or a limit is left out with a startup warning naming
the path and the reason, never the file's text. It does not stop Pluto. Skills
are read once, when the runtime is built; changes take effect after `/resume` or
a restart. A skill adds no permission and no read root.

### How an agent uses a skill

| Tool | What it returns |
|---|---|
| `load_skill` | the instructions and the file list, as read at startup |
| `read_skill_file` | lines of one file in the skill directory, as it is on disk now |

The `build` agent and any agent with `tools = "all"` have both. The `plan` agent
has neither. An agent with a tool list names the ones it wants; see
[AGENTS_AUTHORING.md](AGENTS_AUTHORING.md#skills). With no usable skill, neither
tool exists and nothing about skills is sent. [TOOLS.md](TOOLS.md#load_skill)
has the tools' limits.

**Cost.** Every request of an agent with `load_skill` carries the list. One
skill takes about 35 bytes plus its name, source label, and description. Once
for all skills, the introduction takes about 450 bytes and the two tool schemas
about 1,350. The list is cut at 64 KiB, in name order, with a line counting the
skills left out. `/context` includes these bytes. If a request does not fit the
model window, the error gives the size of the skill list.

### Running a skill's scripts

A skill's scripts run through `bash` under the usual sandbox and approval rules.
The platform sandbox can read skills under the workspace, `~/.agents/skills`,
and `~/.claude/skills`. It **cannot** read `~/.pluto/skills`, because
`~/.pluto` is protected state. To run a script there, `bash` needs
`execution: "host"`, which asks for approval. `load_skill` tells the model this.
To run a skill's scripts inside the sandbox, keep the skill outside
`~/.pluto`.

## `[mcp]`

MCP servers whose tools the agents can call. A server is a program that Pluto
starts (`stdio`), or a service that Pluto reaches at a URL (`http`). Pluto starts
or connects to them with each session, in the TUI, `pluto run`, and
`pluto acp`, and ends that with the session.

```toml
[mcp.servers.docs]
transport = "stdio"
command = "npx"
args = ["-y", "@example/docs-server"]
env = { DOCS_TOKEN = "${env:DOCS_TOKEN}" }
```

```toml
[mcp.servers.search]
transport = "http"
url = "https://example.com/mcp"
headers = { Authorization = "Bearer ${env:SEARCH_TOKEN}" }
```

**A program runs with your own rights, outside Pluto's sandbox.** It can read
and change whatever you can. Approval covers the calls of its tools, not what the
program does by itself. **A service gets your headers and the arguments of each
call.** Add only servers you trust.

| Key in `[mcp]` | Meaning | Default |
|---|---|---|
| `enabled` | `false` starts no server | `true` |
| `startup_timeout_secs` | time for a server to start and list its tools | `15` |
| `tool_timeout_secs` | time for one tool call | `120` |
| `tool_loading` | `"auto"`, `"direct"`, or `"on_demand"`; how MCP tool definitions reach the model | `"auto"` |

Pluto chooses the mode once when it registers the session's MCP tools. `auto`
uses on-demand loading when all MCP definitions together exceed 10% of the
context window; otherwise it uses `direct`. If the window is unknown, Pluto uses
the same sizing input as its tool-room calculation. Switching agents or models
does not change the choice. `direct` includes tool definitions in each request
as before. `on_demand` sends the tool names in the system message and loads a
definition only when the model searches for it.

| Key in `[mcp.servers.<name>]` | Meaning |
|---|---|
| `transport` | required; `"stdio"`, or `"http"` (also `"streamable-http"`) |
| `command` | `stdio`, required; a program on your `PATH`, or a path. A relative path starts at the workspace |
| `args` | `stdio`; its arguments |
| `env` | `stdio`; variables for the server only |
| `url` | `http`, required; the `http` or `https` address of the server |
| `headers` | `http`; headers of every request |
| `enabled` | `false` keeps the entry but does not start it |
| `enabled_tools` | the only tools to use, by the server's own names; unset means all |
| `startup_timeout_secs`, `tool_timeout_secs` | instead of the ones in `[mcp]` |

A name has 1 to 32 letters, digits, `_`, or `-`.

Pluto supports the protocol versions 2024-11-05, 2025-03-26, 2025-06-18, and
2025-11-25. Pluto reads global servers from this file. It also reads
`<workspace>/.mcp.json` for the current session. It does not search parent or
child folders. ACP clients may also send servers and additional directories in
`session/new` and `session/load`; see [ACP session inputs](#acp-session-inputs).

### ACP session inputs

An ACP request's `mcpServers` and `additionalDirectories` apply only to the
session that request creates or loads. `session/load` uses the directories and
servers in its own request. Pluto does not remember them from an earlier
session.

Client MCP values are literal. `${env:NAME}` in a command argument, environment
value, URL, or header is passed as those characters; Pluto does not expand it.
Client servers use the `[mcp]` startup and tool timeout values, and
`[mcp].enabled = false` disables them. All tools of a usable client server are
enabled.

ACP accepts stdio and Streamable HTTP servers. Pluto skips an entry when it:

- uses SSE or another unsupported transport;
- has a non-UTF-8 command or a relative command path with a separator;
- contains NULs, invalid environment or header names/values, or duplicate
  environment or header names;
- sets a reserved header;
- uses a URL other than HTTP(S); or
- sends credentials to a non-local server over unencrypted HTTP.

Other entries in the request still start and the failure is reported. An
absolute command path or a bare command such as `npx` is accepted.

A server name that already follows the `[A-Za-z0-9_-]{1,32}` namespace grammar
is used unchanged. Other names are normalized to a short safe prefix plus a
SHA-256 suffix. If two client names normalize to one key, neither starts. A key
used by `config.toml`, `.mcp.json`, or the client request is rejected in every
source that uses it.

Each additional directory must be an absolute path to an existing folder. Pluto
canonicalizes them, removes duplicates and the workspace root, then adds them
to that session's read roots. Reading, listing, and searching those folders
needs no question. Writes still ask for external-write approval. Protected roots
and credential files keep the same rules as `[access].extra_read_roots`. A file
link into an additional directory is accepted only when its canonical target
stays inside an allowed root.

### Project `.mcp.json`

This file is JSON. Put entries under `mcpServers`:

```json
{
  "mcpServers": {
    "docs": {
      "type": "stdio",
      "command": "npx",
      "args": ["-y", "@example/docs-server"],
      "env": { "DOCS_TOKEN": "${env:DOCS_TOKEN}" }
    },
    "search": {
      "type": "http",
      "url": "https://example.com/mcp",
      "headers": { "Authorization": "Bearer ${env:SEARCH_TOKEN}" }
    }
  }
}
```

`type` can be `stdio`, `http`, or `streamable-http`. Without `type`, a lone
`command` means `stdio`, and a lone `url` means `http`. Both or neither is an
error. `args`, `env`, and `headers` follow the rules above. `enabled`,
`enabled_tools`, `startup_timeout_secs`, and `tool_timeout_secs` also work.
Timeouts use the `[mcp]` defaults when omitted. Unknown fields and unsupported
transports make that entry unusable. Other entries still work.

Pluto does not expand `${VAR}` or `${VAR:-default}` in this file. Use
`${env:NAME}` as the whole value in `env`, or inside `headers`. A reference in
`command`, `args`, or `url`, or inside other text in an `env` value, makes the
entry unusable. Pluto does not read a named variable until that entry is
approved.

The TUI shows every unapproved entry before the session starts. Choose Skip,
Allow until Pluto exits, or Always allow in this workspace, then press Enter.
Esc skips all entries. Approval covers the entry shown, not the files its
command runs. A script named by the command can change without another
question. Changes to the command, arguments, environment or headers, URL,
enabled tools, or timeouts require approval again. Changing `enabled` does not.
Names used by both `config.toml` and `.mcp.json` are rejected in both files.

`pluto run` and `pluto acp` do not ask and do not use approvals saved by the
TUI. They skip project servers and report `--trust-project-mcp` unless you
pass that flag. The flag uses every valid project entry for that process only.
It is independent of `--yolo`; neither flag implies the other. MCP tool calls
still follow the usual approval policy.

Always allow entries are stored in `~/.pluto/state.toml`, under
`mcp_project_trust` and the workspace key. To withdraw one approval, delete
that server's entry from the matching workspace table. Removing the file or
changing its server name does not reuse the old approval.

**Environment.** A `stdio` server gets the values in `env` and these variables of
yours: `HOME`, `LANG`, the standard `LC_*` names, `LOGNAME`, `PATH`, `SHELL`,
`TEMP`, `TERM`, `TMP`, `TMPDIR`, `USER`, `XDG_CACHE_HOME`, `XDG_CONFIG_HOME`,
and `XDG_DATA_HOME`. It gets nothing else. Its working directory is the
workspace.

**Secrets.** Write `"${env:VAR}"` to pass on your variable `VAR`.

- In `env` it MUST be the whole value. Inside other text it is not replaced.
- In `headers` it can also stand inside other text, more than once, as in
  `"Bearer ${env:VAR}"`. What a variable holds is not read for references again.
  A `${env:` that is not followed by a name and `}` makes the entry unusable.
- No other key reads variables.

If `VAR` is not set, the server fails. `bash` cannot see a variable that any
entry names, also if the server is disabled or failed. The variables that every
`stdio` server gets anyway, such as `PATH`, stay visible to `bash`. Pluto keeps
values of 8 bytes or more out of its logs and messages: each value of a
variable, and each whole header. It does **not** hide:

- what a server puts into a tool result or a description; the model gets it;
- a secret written into this file as plain text; a command approved for the host
  can read the file.

**Servers at a URL.** Pluto speaks the Streamable HTTP transport.

- Unencrypted `http` is for this machine: `localhost`, `127.0.0.1`, `[::1]`. For
  another host, an entry with headers or with a password in the URL needs
  `https`. This rule does not cover a key elsewhere in the URL.
- For this machine Pluto uses no proxy. For another host your proxy variables
  apply.
- A redirect is followed only to the same scheme, host, and port, only with
  status 307 or 308, and at most 3 times.
- Pluto sets `Accept`, `Last-Event-ID`, `MCP-Protocol-Version`, and
  `Mcp-Session-Id` itself. An entry cannot set them.
- A tool call is sent once. If its answer breaks off, Pluto may ask for the rest,
  but does not send the call again.
- Pluto does not open the stream on which a server sends messages by itself. So
  it notices that a server is gone only at the next call.
- If Pluto cannot connect, only that call fails, and the next one tries again.
  Once the server has forgotten the session, the server stays closed until you
  restart the session.
- At the end of a session Pluto asks the server to end it, and waits a few
  seconds at most.

Not supported: OAuth and other logins, the old HTTP and SSE transport, and a new
session in place of one that the server has forgotten. For a server that needs a
token, put the token into a header.

**Start and failures.** Pluto waits until every server is ready or its time is
up. The TUI and `pluto run` say so on stderr; `pluto acp` writes it to the log.
A server or tool that cannot be used is left out with a warning, and the session
starts without it. That holds too for a server at a URL that cannot be reached
at the start. The TUI and ACP show the warning in the session, and `pluto run`
on stderr. If a `stdio` server ends later, or a server at a URL forgets the
session, its calls fail until you restart the session.

`/mcp` shows each configured server: its transport, whether it is connected, has
closed, or could not be reached at the last attempt, with how many tools, why it
failed, and the tools that were left out.

Mock and offline runs start no server.

[TOOLS.md](TOOLS.md#tools-of-mcp-servers) has the names, the approval, and the
limits of the tools.

## `[tools]`

Limits and guardrails for the agent's tool calls:

| Key | Values | Default |
|---|---|---|
| `max_output_bytes` | captured output per tool call | `65536` (64 KiB) |
| `max_file_bytes` | largest file a tool reads | `16777216` (16 MiB) |
| `command_timeout_secs` | per foreground command (and background runner stdin handshake) | `120` |
| `sandbox` | `auto`, `off` | `auto` (sandbox when the platform offers one) |
| `approval` | `ask`, `auto_approve` | `ask` |

`auto_approve` does not answer for files outside the workspace; see
[`[access]`](#access).

`command_timeout_secs` bounds foreground `bash` commands and, for background
jobs started with `bash` `run_in_background: true`, only the external-runner
stdin JSON handshake (a runner that never reads stdin fails as `failed` after
that deadline). Background jobs themselves have no default wall-clock timeout;
an optional per-call `timeout_secs` (`1..=2592000` seconds, valid only with
`run_in_background: true`) ends an individual job with status `timed_out`.
Background jobs survive turn completion and `Esc` cancellation and stop on
`bash_kill`, their own `timeout_secs`, or session/runtime shutdown (TUI quit,
`/resume`, ACP session shutdown, or `pluto run` exit). They never
reattach after a Pluto process restart or crash. Each session runtime allows at
most 8 active jobs (`running` plus `cancelling`) and retains 32 unpinned
terminal jobs, with a 256 KiB byte ring per output stream.

`[tools.sandbox_runner]` overrides the sandbox backend with an `executable` and
`args`. With `sandbox = "off"` confinement is disabled and a sandboxed `bash`
call requires host approval.

### `[tools.web_search]`

`enabled` (default `true` in the generated config — a hand-written
`[tools.web_search]` table without `enabled` turns it **off**), `provider`
(default `metasearch`, with `tavily`/`brave` fallbacks), `timeout_secs` (30),
`default_max_results` (5), and per-provider `api_key_env` / `base_url`.

## `[runtime]` (headless `pluto run`)

The endpoint and limits for headless runs. Every key is optional, including
`model`: `pluto run` still refuses to start without one, from `--model`,
`default_model`, a `[providers.*]` section or this key. The rest default as:
`provider_id = "openai-compatible"`,
`base_url = "https://api.openai.com/v1/chat/completions"`,
`api_key_env = "OPENAI_API_KEY"`, plus the same tool limits as `[tools]`.
In particular, `[runtime]`'s `command_timeout_secs` has the same scope: it
bounds foreground `bash` commands and the background runner stdin handshake,
not background job lifetime. Headless shutdown closes background admission and
kills remaining jobs before `pluto run` exits, so a model that needs their
output must read or wait for it with `bash_output` before finishing.

`[runtime.retry]` below is the exception to "headless only": the interactive
session reads it too, so a `[runtime]` table may exist for that alone.

### `[runtime.retry]` — retrying a failed model request

A request that fails **before any of its response was used** is sent again: an
upstream 5xx reported inside the stream, a rate limit, HTTP 408/429/5xx, a
dropped connection, a first byte that never arrives. Each retry waits an
exponentially growing, jittered interval and says so in the transcript.

| Key | Meaning | Default |
|---|---|---|
| `max_attempts` | total attempts, the first included; `1` turns retrying off; at most `10` | `3` |
| `initial_backoff_ms` | the first wait; doubles each retry; at least `1` | `500` |
| `max_backoff_ms` | no single wait is longer than this; not below `initial_backoff_ms` | `8000` |

The wait is between half and all of the doubled interval, so the defaults wait
250–500 ms, then 500–1000 ms. Pressing Esc during a wait cancels the turn at
once. A retry does not count against `max_model_requests`: it repeats one model
request, it is not another round trip.

Never retried, because repeating cannot help: a missing credential, a bad
configuration, an HTTP 4xx other than 408 and 429, a stream that went silent
after it began. And never once any part of the response has been used — text,
reasoning, a tool-call draft, an assembled tool call — since a second request
would duplicate it; the error is final and the partial turn is kept.

A provider's `Retry-After` is not read, so a rate limit waits the schedule above
rather than the interval the provider asked for. Unlike the rest of the file,
unknown keys in this table are an error, so a misspelled `max_attempt` cannot
leave the default in force while looking like a setting.

### `[runtime.budget]` — per-turn resource limits

Applies to `[[agents]]` entries too, as `[agents.budget]` per agent:

| Key | Meaning | Default |
|---|---|---|
| `max_model_requests` | model round-trips per turn (alias `max_round_trips`) | `800` |
| `max_active_secs` | wall-clock per turn | `14400` (4 h) |
| `max_model_silence_secs` | silence before/between model events; summary compaction also has a 3× overall deadline | `120` |
| `max_total_tokens` | opt-in; only where the provider reports usage | unset |
| `max_no_progress_model_requests` | consecutive requests without progress; `false` disables | `12` |

## `[[agents]]` — agents defined in TOML

Additional agents alongside the built-ins and `~/.pluto/agents/` markdown files:

```toml
[[agents]]
name = "reviewer"
provider = "openrouter"
system_prompt = "You are a rigorous code reviewer."
tools = "all"            # "all", "none", or a list of tool names
# max_history_bytes = 200000   # unset: sized from the model's context window

[agents.budget]
max_model_requests = 400
```

Unknown keys in the file are ignored so newer Pluto versions stay readable by
older ones — which also means a typo fails silently, so prefer changing values
through the TUI where a picker exists. Keys that were *removed* (currently
`runtime.max_turns` and `agents.*.max_turns`) are rejected with the replacement
named in the error.
