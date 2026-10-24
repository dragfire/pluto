# Authoring custom agents

An agent is a system prompt plus a tool allowlist, a turn limit, and optionally a
pinned model. Pluto ships two — `build` and `plan` — and loads yours from
`~/.pluto/agents/`. Every frontend reads the same catalog, so an agent you write
once is available in the TUI, in `pluto run`, and in ACP.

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
| `tools` | `"all"` | `"all"`, `"none"`, or a list of tool names. Registered tools include `read_file`, `list_directory`, `write_file`, `edit_file`, `search_files`, `bash`, and the root-only delegation tools listed below. See [filesystem write and revision guarantees](#filesystem-writes-and-revision-evidence). |
| `budget` | see below | Per-prompt-turn resource limits. A TOML table, so it must come after every scalar key in the block. |
| `max_history_bytes` | derived | Omit it: the budget is then sized from the serving model's context window, and re-sized on every model switch. |

An unknown key is an error, not a silently ignored setting — a `max_tokens` typo
for `max_history_bytes` would otherwise run the agent under a limit nobody chose.
The same rule is what rejects the removed `max_turns` key.

### Filesystem writes and revision evidence

`write_file` may replace an existing file only when the current revision matches
either this session's `read_file` record or an explicitly supplied
`expected_sha256`. This applies to root and child agents. A child's read ledger
is fresh, so reading a file in the parent does not authorize a child to replace
it. Creating a new file is unaffected. Unless the agent already has the current
explicit digest, this adds a read step for agents that previously overwrote
files without first seeing their current contents. The rule also applies to
root writes: a child may finish after the root's last read, so an ungated root
overwrite could erase the child's completed update. This adds provider and
tool-token work to single-agent workflows that previously overwrote blindly.
After a missing or stale revision refusal, read the current file and base the
replacement on it, or provide its current `expected_sha256` if already known.

Writes through `write_file` and `edit_file` share a process-wide per-path lock
and revision checks. `bash`, editors, and other processes do not use that lock
and are not attributed in the bounded changed-file report. If their update is
still visible at a digest check and differs from the caller's read or expected
revision, the filesystem tool refuses the write. An external update that races
after the final check and before rename can still be overwritten. Shell and
external writes are not guaranteed to be detected. See
[the `edit_file` small-model friction notes](plans/done/EDIT_TOOL_SMALL_MODEL_FRICTION.md)
for related edit refusal and recovery tradeoffs.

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

## Delegating to another catalog agent

An agent can delegate only to a name already in the active `AgentCatalog`:
built-ins `build` and `plan`, configured `[[agents]]`, files under
`~/.pluto/agents/`, or the command-line `--agent-file`. There is no separate
subagent definition format or frontmatter key. The `delegate` tool builds its
agent-name enum from that catalog, so unknown names fail at the tool boundary.

The root agent gets five delegation tools when its runtime supports them:
`delegate`, `subagent_status`, `subagent_send`, `subagent_result`, and
`subagent_cancel`. They are depth-one: a child receives its own model, session,
budget, tool filter, and transcript, but it does not receive these five tools
and cannot delegate again.

`delegate` accepts `mode = "await"` by default, or `"spawn"` / `"detached"`:

| Mode | When the root tool returns | Ownership |
|---|---|---|
| `await` | after the child finishes and returns its bounded outcome | owned by the current prompt operation |
| `spawn` | immediately with the stable child id | owned by the current prompt operation; its result can be collected while the root continues |
| `detached` | immediately with the stable child id | survives the current prompt operation and remains available to later turns |

The child runtime appends reporting instructions to the child's system prompt;
it does not change the root prompt or add a catalog setting. A child report uses
`Summary`, `Verification`, and `Unresolved` sections (or `Remaining work` for
the last section), lists checks it actually ran and their outcomes, says
`Not run` with a reason when it ran no checks, and states remaining work or
`None`. The outcome parser only extracts text the child supplied. Partial or
unstructured reports retain the bounded fallback and do not acquire fabricated
verification claims.

When a detached child finishes, Pluto leaves a bounded completion notice
pending for the root. At the next accepted model-request boundary, Pluto
atomically inserts the notice into root history and marks it delivered. The
root sees the child id, title, terminal status, and an instruction to call
`subagent_result`. The bounded report stays in the durable child result and is
returned on request; resuming the root does not restart the child.

The TUI supports all three modes and exposes the selected live child as a visible
cancellation target: `Alt+j` / `Alt+k` selects root or child work, `Esc` cancels
that selected child, and `Ctrl+o` opens its transcript. With no selected child,
`Esc` keeps its normal root-cancellation behavior. Child output and token use
stay scoped to the child view; they do not replace the root response or root
context meter.
Host-bound child tool calls enter the same approval modal, routed to the exact
child id and request id. Root approvals have priority; queued child approvals
remain available after the root prompt ends.

Headless `pluto run` supports only operation-owned `await` and `spawn` and
denies host-bound approvals because it has no trusted human channel. ACP v1 has
no nested-agent record, so its adapter uses ordinary tool-call updates with
parent scope and the exact issuing occurrence in `_meta`; child runs and their
messages retain a scoped id and title. ACP supports operation-owned delegation
and host approvals, while `detached` remains unavailable.

The runtime allows at most four live children. Status pages, `subagent_result`
id lists and pages, and `subagent_cancel` id lists are each capped at 32; a status page is
at most 40 KiB. A terminal child outcome is at most 16 KiB. The shared tracked
change ledger holds at most 1,024 paths written through `write_file` and
`edit_file`; repeated edits collapse to one path, and shell writes are not
observable in that ledger. A reported change list can therefore be incomplete
and marks that limitation.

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
