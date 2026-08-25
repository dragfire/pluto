# Authoring custom agents

An agent is a system prompt plus a tool allowlist, a turn limit, and optionally a
pinned model. Pluto ships two — `build` and `plan` — and loads yours from
`~/.pluto/agents/`. Every frontend reads the same catalog, so an agent you write
once is available in the TUI, in `pluto run`, and to any future ACP or pipeline
frontend.

## File format

One `*.md` file per agent in `~/.pluto/agents/`. The `+++` block is TOML; the
body is the system prompt.

```markdown
+++
name = "reviewer"                 # optional; defaults to the file stem
provider = "openrouter/claude"    # optional; omit to follow the active model
description = "Reviews a diff"    # one-line blurb in /agent and the picker
tools = ["read_file", "search_files"]
max_history_bytes = 200000        # optional; omit to size from the model window

[budget]                          # optional; every field defaults on its own
max_model_requests = 400
max_active_secs = 3600
max_model_silence_secs = 120     # reset by every provider event
max_total_tokens = 2000000        # optional; omit for no token cap
+++

You are a meticulous code reviewer. Read the diff, then report defects with
concrete failure scenarios. Do not modify the workspace.
```

Markdown rather than a TOML string because a system prompt is prose: it wants
paragraphs, lists, and a diff-readable history.

Pluto appends runtime framing to that body on every provider request: the
authoritative current tool set, workspace path rules, and tool-call concurrency
behavior. This framing is not stored in session history, so a live agent switch
replaces it on the next request without adding synthetic conversation messages.

### Keys

| Key | Default | Notes |
|---|---|---|
| `name` | file stem | A value that disagrees with the stem wins, and is warned about. |
| `provider` | unpinned | Unpinned agents follow whatever model is active, which keeps "which agent" and "which model" independent choices. A value pins the agent to one model regardless of `/model`. |
| `description` | none | Shown beside the name in `/agent` and the picker. |
| `tools` | `"all"` | `"all"`, `"none"`, or a list of tool names. Registered tools: `read_file`, `list_directory`, `write_file`, `edit_file`, `search_files`, `bash`. |
| `budget` | see below | Per-prompt-turn resource limits. A TOML table, so it must come after every scalar key in the block. |
| `max_history_bytes` | derived | Omit it: the budget is then sized from the serving model's context window, and re-sized on every model switch. |

An unknown key is an error, not a silently ignored setting — a `max_tokens` typo
for `max_history_bytes` would otherwise run the agent under a limit nobody chose.
The same rule is what rejects the removed `max_turns` key.

### The prompt turn budget

An *prompt turn* is one prompt and everything it causes: every provider round
trip, every tool batch, and the assistant text in between, up to the point the
agent goes idle. The budget bounds that unit of work — not the session, and not
a single request. Each field defaults independently, so overriding one dimension
leaves the others alone.

| Key | Default | Notes |
|---|---|---|
| `max_model_requests` | 800 | Provider requests, regardless of how many tool calls each returns. Batching well is therefore rewarded. |
| `max_active_secs` | 14400 (4h) | Wall time spent *working*. Time waiting for you to answer an approval prompt is excluded. |
| `max_model_silence_secs` | 120 | Longest wait before the first provider event or between later events. It resets after every event, so it detects a hung request without capping a healthy long stream. |
| `max_total_tokens` | none | Opt-in, and best-effort: not every provider reports usage, and one that does not gets a warning rather than a false guarantee. |

Zero is rejected at parse time — a budget of zero would mean the agent may not
do anything.

Running out is not a failure. The agent persists whatever it produced, explains
which limit it hit, and returns to idle; sending a follow-up message continues
from there under a completely fresh budget. Nothing resumes on its own. The
silence watchdog is different: it reports a provider fault, because a request
that produces no event has not reached a normal budget boundary.

## Where agents come from

Loaded in this order, which is also the order they cycle in:

1. built-ins `build` and `plan`
2. `[[agents]]` entries in `~/.pluto/config.toml`
3. `~/.pluto/agents/*.md`, sorted by file name
4. `--agent-file <path>`

`build` and `plan` are reserved: sources 2 and 3 cannot take those names. Only
`--agent-file` may shadow a built-in, because naming a file on the command line
is an unambiguous one-shot decision. Two persistent definitions of one name is a
hard error rather than a precedence rule, so editing the wrong file can never
look like a change that did nothing.

## Using them

| | |
|---|---|
| `/agent` | open the picker |
| `/agent reviewer` | switch directly |
| **Shift+Tab** | cycle to the next agent |
| `pluto --agent reviewer` | start on one |
| `pluto --agent-file ./reviewer.md` | load and start on a file, shadowing allowed |
| `pluto run --agent reviewer --prompt-file p.txt` | headless |

A switch requested while a turn is in flight is **queued, not dropped**: the
status line shows `[build →reviewer]`, the transcript records that it was
queued, and it applies the moment the turn ends. A turn keeps one agent's system
prompt and tool allowlist from start to finish.

The active agent is written to `[agent] active` in `~/.pluto/config.toml`. The
per-workspace last agent and the recent-agent list live in
`~/.pluto/state.toml`, which is machine-written and not meant to be edited.
