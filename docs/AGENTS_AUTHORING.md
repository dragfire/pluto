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
max_turns = 40
max_history_bytes = 200000        # optional; omit to size from the model window
+++

You are a meticulous code reviewer. Read the diff, then report defects with
concrete failure scenarios. Do not modify the workspace.
```

Markdown rather than a TOML string because a system prompt is prose: it wants
paragraphs, lists, and a diff-readable history.

### Keys

| Key | Default | Notes |
|---|---|---|
| `name` | file stem | A value that disagrees with the stem wins, and is warned about. |
| `provider` | unpinned | Unpinned agents follow whatever model is active, which keeps "which agent" and "which model" independent choices. A value pins the agent to one model regardless of `/model`. |
| `description` | none | Shown beside the name in `/agent` and the picker. |
| `tools` | `"all"` | `"all"`, `"none"`, or a list of tool names. Registered tools: `read_file`, `list_directory`, `write_file`, `edit_file`, `search_files`, `bash`. |
| `max_turns` | 80 | LLM round-trips per operation before the agent faults. |
| `max_history_bytes` | derived | Omit it: the budget is then sized from the serving model's context window, and re-sized on every model switch. |

An unknown key is an error, not a silently ignored setting — a `max_tokens` typo
for `max_turns` would otherwise run the agent under a limit nobody chose.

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
