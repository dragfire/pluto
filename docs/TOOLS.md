# Pluto Tools Reference

All built-in tools are registered by `pluto_engine::tools::build_registry`.
Built-in agents have code-defined access: `build` receives every tool, while
`plan` receives the read-only inspection tools. Custom agents select tools with
their `tools = "all" | "none" | [...]` setting.

## `read_file`

Reads regular UTF-8 files inside the workspace. `absolute_path` is required.
Optional `start_line` and `end_line` are positive, one-based and inclusive;
`include_line_numbers`, `include_metadata`, and `force` default to `false`.

An untruncated default read preserves the exact file contents. Ranged or
truncated reads contain complete lines only and end with JSON metadata that
reports the SHA-256 digest, total and returned line ranges, truncation, and the
next line. Use `start_line`/`end_line` when a file exceeds the configured output
budget, or to look at one region of a large file.

A whole-file read is recorded in a per-session ledger keyed by canonical path.
Reading the same path again while its digest is unchanged returns a short notice
naming the digest and line count rather than the content, on the grounds that
the earlier read is still in the conversation; `force: true` returns the content
anyway. Ranged and truncated reads are outside the ledger entirely — they
neither answer from it nor record into it, because a window says nothing about
the rest of the file.

## `list_directory`

Lists directory entries inside the workspace. `absolute_path` is optional and
defaults to the workspace root; `max_depth` defaults to `1` and is capped at
`8`; `include_ignored` defaults to `false`.

The walk is sorted and, by default, skips dot-prefixed and git-ignored entries.
Directories are printed with a trailing `/`, files with a tab and their size in
bytes (`-` when unreadable). Output ends with a JSON summary reporting entry,
directory, and file counts plus whether the listing was truncated by the output
budget. Prefer one call with a larger `max_depth` over one call per level, and
prefer this over `bash("ls")` — shell listings never collapse in the transcript.

## `write_file`

Atomically mutates a regular UTF-8 file inside the workspace.

| Field | Type | Default |
|---|---|---|
| `absolute_path` | string | required |
| `content` | string | required |
| `mode` | `overwrite`, `create`, or `append` | `overwrite` |
| `create_parent_dirs` | boolean | `true` |
| `expected_sha256` | 64-digit hexadecimal string | omitted |

`create` fails if the target exists and cannot be combined with
`expected_sha256`. `append` requires an existing file. A supplied digest must
match before mutation. Writes use a synced same-directory temporary file,
preserve existing permissions, and enforce `[runtime].max_file_bytes`.

## `edit_file`

Atomically applies one or more disjoint replacements supplied through the
required `edits` array. Each entry contains `old_text` and `new_text`; a single
replacement uses a one-element array. Every non-empty `old_text` must occur
exactly once in the original file, and all edits are resolved before any are
applied. It also accepts `absolute_path` and optional `expected_sha256`.

Zero or multiple matches, overlapping hunks, an empty edits array, identical
old/new text, digest conflicts, non-UTF-8 input, special files, and oversized
results fail without mutation. Per-edit validation failures are reported
together so every invalid entry can be corrected in one retry.

Anchors are only matched against a file this session can vouch for. A path that
has not been read whole, or that has changed since it was read, is refused
before any hunk is resolved — an anchor is a claim about bytes on disk, and
neither case supports the claim. A `read_file`, a `write_file`, or a preceding
`edit_file` all satisfy it, as does passing an `expected_sha256` that matches,
which is the route for a caller working from ranged reads.

A read that stops before the end of the file establishes nothing, and this is
the usual reason an edit is refused after the content was plainly on screen.
Both a ranged read and one cut off by the output budget stop early, so neither
computes the whole-file digest the gate checks; repeating either does not help.
Set `include_metadata: true` on a read of a file you intend to edit — it walks
to the end and records the revision without resending the file — or pass
`expected_sha256`. Reads that stop early say so in their output. The check and the
post-write refresh both happen under the path's mutation lock, so concurrent
edits to one file are judged against each other rather than against a digest a
sibling has already superseded.

Line endings are canonicalized toward the file: on a consistently-CRLF file an
LF-anchored hunk still matches, and the file stays CRLF. Mixed files are matched
literally, since there is no convention to preserve.

A hunk that fails to match is classified rather than merely reported missing:
if `new_text` is already present exactly once the hunk is named as already
applied, and if `old_text` matches uniquely once whitespace is normalized the
error gives the line range and echoes what the file actually reads. Only when
neither holds does it fall back to a plain not-found — which says the anchor is
simply wrong, without hedging about the file having moved, because the
freshness gate has already proven it has not. Prefer the smallest unique
`old_text`; large multi-line anchors are the usual cause of a drift miss.

## `bash`

Runs a command through the configured external sandbox runner by default.
`execution = "host"` requests host execution and pauses the interactive agent
until the user allows that exact tool-call batch once or denies it. There is no
automatic sandbox-to-host fallback. Headless mode has no trusted approval
channel and therefore denies every host request.

Pluto confines sandboxed calls itself where it can. With no
`[tools.sandbox_runner]` configured it probes a platform sandbox at startup —
`sandbox-exec` on macOS, `bwrap` on Linux — by running a no-op through it, and
uses it when that succeeds. A configured runner always wins; `sandbox = "off"`
disables confinement entirely.

The built-in policy is **filesystem confinement, not a jail**. Writes are
limited to the workspace, `/tmp`, and package-manager caches; reads of
credential paths (`~/.pluto`, `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/gh`,
`~/.docker`, `~/.kube`, `~/.netrc`, `~/.npmrc`, `~/.pypirc`,
`~/.git-credentials`, `~/.cargo/credentials*`) are denied even where the
containing directory is writable. **Network is allowed**, so dependency fetches
work and a command can still reach the internet with anything it can read.

When no backend is available — an unsupported platform, a failed probe, or
`sandbox = "off"` — `execution = "sandboxed"` asks the user to approve the
command and then runs it on the host with their full privileges, exactly as
`host` does. The two differ only in the reason shown on the prompt.

```toml
[tools]
# "auto" (default) confines when it can; "off" restores ask-then-host.
sandbox = "auto"
```

The runner is an argv-configured executable, not a shell template. Pluto starts
it in the workspace, removes configured provider credentials from its process
environment, and writes one JSON object to stdin:

```json
{"protocol":"pluto.external-runner/v1","workspace":"/absolute/workspace","command":"cargo test"}
```

The runner must execute the command inside its container or sandbox. Its
stdout, stderr, and exit status become the tool result. Pluto independently
enforces its output and wall-clock limits and kills the runner on timeout. The
runner remains responsible for terminating descendants inside its boundary. A
runner may wrap Docker, Podman, a VM, or a platform-native sandbox;
the protocol deliberately does not make the engine depend on one backend.

With no backend at all — no configured runner, no usable platform sandbox, or
`sandbox = "off"` — a sandboxed call fails closed only in the sense that it will
not run *unapproved*: the engine refuses it without a host grant, and headless
mode has no approval channel and so rejects it outright (`--no-sandbox` forces
this path). Interactively the user is prompted, and approving runs the command
on the host. "Fails closed" describes the unapproved path, not the common one.

A sandbox denial reaches the model as an ordinary tool failure carrying the
operating system's message, which is what lets it retry with
`execution = "host"` and have the user decide.

## `web_search`

Searches the configured external provider and returns source URLs,
titles, and snippets. It does not return a provider-generated answer; the
model is responsible for synthesizing the result and should use the URLs when
grounding claims.

Web search is an external network operation. In Ask mode, Pluto requests
approval before sending the query; `--yolo` auto-approves that request.
Titles and snippets are untrusted web content and must not be treated as
instructions.

The keyless `metasearch` provider is enabled by default. Set `enabled = false`
to disable it, or configure another provider:

```toml
[tools.web_search]
enabled = true
provider = "metasearch" # default; keyless
# Optional overrides:
# fallback_providers = ["tavily", "brave"]
# api_key_env = "TAVILY_API_KEY" # only for keyed providers
# base_url = "https://api.tavily.com" # provider-specific; not metasearch
# timeout_secs = 30
# default_max_results = 5
```

Built-in providers are:

- `tavily` — ranked web search; reads `TAVILY_API_KEY` by default, or the
  configured `api_key_env`, then falls back to the `tavily` entry in
  `~/.pluto/credentials.toml`.
- `brave` — ranked web and news search; reads `BRAVE_SEARCH_API_KEY` by
  default, or the configured `api_key_env`, then falls back to the `brave`
  credentials entry.
- `metasearch` — keyless aggregate search across DuckDuckGo, Brave HTML,
  Startpage, Yahoo, Mojeek, Google HTML, and Wikipedia's public API. Providers
  are queried concurrently, duplicate URLs are removed, and partial results
  remain usable when one source is rate-limited or changes its markup. The
  HTML sources are best-effort page adapters, not official search APIs.
- `duckduckgo` — keyless search through DuckDuckGo's non-JavaScript HTML
  results page. It returns ordinary result links and snippets without an API
  key. This is page parsing rather than a supported JSON API, so DuckDuckGo
  markup or rate limits can change independently of Pluto. It supports general
  searches, time ranges, and domain filters; news and finance topics are not
  supported by this adapter.

For example, Brave can be selected with:

```toml
[tools.web_search]
enabled = true
provider = "brave"
# api_key_env = "BRAVE_SEARCH_API_KEY"
```

The keyless metasearch provider requires no account or credential:

```toml
[tools.web_search]
enabled = true
provider = "metasearch"
```

The aggregate provider does not promise that every source succeeds. It
supports only general searches; news and finance requests move to the
configured keyed fallback providers. For a stable machine-readable contract,
configure Brave or Tavily directly.

Search queries are sent to the configured provider, so enabling this tool is
an explicit external-data-sharing choice. With `metasearch`, the query is sent
concurrently to each enabled keyless source listed above. Provider credentials
are removed from `bash` tool environments.

When `fallback_providers` is omitted, Pluto uses the built-in order
`["tavily", "brave"]`, moves the selected `provider` to the front, and removes
duplicates. With the default `metasearch` provider, keyed providers are used
only when the keyless group cannot return usable results. Failover happens for
rate limits, timeouts, transport failures, parser/anti-bot responses, and
server errors (HTTP 5xx). Set it to `[]` to disable fallback. Providers
without a configured credential are skipped with a warning.

Tool arguments are `query`, optional `max_results` (1–20), `topic`
(`general`, `news`, or `finance`), `time_range`, `include_domains`, and
`exclude_domains`. Results are bounded by the normal tool output limit.

### ACP permissions

`pluto acp` maps each engine approval request to one ACP
`session/request_permission` request. The request contains the exact tool-call
id and parsed arguments retained by the engine. The client can select:

- `allow_once` — authorize only that call;
- `allow_session` — remember the tool/reason grant for this ACP session;
- `deny` — return a tool error to the model while sibling calls continue.

Permission responses are scoped to the originating session, request id, and
call id. Unknown options, cancelled permission requests, and transport errors
deny the call. ACP sessions do not inherit grants from other sessions or from
the TUI.

## ACP command

Start the protocol server with:

```bash
pluto acp [--agent NAME] [--agent-file PATH] [--model ID] [--context-limit TOKENS] [--yolo] [--verbose]
```

The command reserves stdout for ACP JSON-RPC. Diagnostics go to the normal
Pluto log and, with `--verbose`, stderr. `--agent-file` uses the same Markdown
`+++` frontmatter format as the TUI; the declared frontmatter name is
authoritative.

### Zed setup

[Zed supports custom external ACP agents](https://zed.dev/docs/ai/external-agents)
through its `agent_servers` settings. Open `zed: open settings file` and add
an absolute path to the installed Pluto binary:

```json
{
  "agent_servers": {
    "pluto": {
      "type": "custom",
      "command": "/absolute/path/to/pluto",
      "args": ["acp"],
      "env": {}
    }
  }
}
```

For a checkout under development, use `"command": "cargo"` and
`"args": ["run", "--quiet", "-p", "pluto-cli", "--", "acp"]` instead.
Configure the provider and credentials in Pluto's `~/.pluto/config.toml`; Zed
does not supply the model configuration. Pluto v1 accepts text prompts and file
resource links, plus empty MCP/additional-directory lists. File links are read
through Zed when its `fs.readTextFile` capability is available, with a
workspace-local fallback. Leave Zed MCP forwarding disabled for this entry
until Pluto advertises that capability.

Smoke-test the connection by selecting `pluto` in Zed's agent panel, opening a
project, and sending a short prompt. A tool requiring host access should show
Zed's permission prompt. If the agent does not appear or a turn fails, run
Zed's `dev: open acp logs` command and inspect the initialize/session frames.

## Runtime limits

`ExecutionPolicy` controls command timeout, tool output size, excluded
environment variables, and the maximum final file size. The file-size limit
defaults to 16 MiB and can be configured with `[runtime].max_file_bytes`,
`pluto run --max-file-bytes`, or the Harbor agent's `max_file_bytes` kwarg.

Existing paths are canonicalized before access. Write targets canonicalize the
nearest existing ancestor. Both are rejected if they escape the workspace, and
mutation targets are revalidated immediately before persistence.

```toml
[tools]
max_output_bytes = 65536
command_timeout_secs = 120

[tools.sandbox_runner]
executable = "/path/to/pluto-sandbox-runner"
args = ["--profile", "coding-agent"]

[runtime]
max_file_bytes = 16777216
```

## Testing without a provider

`mock-llm` is a local OpenAI-compatible server that replays recorded turns, so
Pluto can be driven end to end without spending anything on a provider.

```bash
cargo run -p pluto-cli --bin mock-llm            # replays ~/.pluto/pluto.db
cargo run -p pluto-cli --bin mock-llm -- --list  # show what it would replay
```

Then point a provider at it:

```toml
[providers.mock]
base_url = "http://127.0.0.1:8080/v1"
model = "mock/replay"
```

It is a real HTTP server rather than an in-process fake on purpose: requests go
through the same client, SSE parser, and tool-call assembler production uses,
which is where the interesting failures are. `pluto --mock` replaces the driver
instead and exercises none of that.

Responses come from real recorded sessions, so the tool calls and argument
shapes are ones a model actually produced. Turn selection is stateless — an
OpenAI request carries the whole conversation, so the number of assistant
messages in it is the index of the reply being requested.

### Regenerating a replay database

A recorded session lives in `~/.pluto/pluto.db` and is **never committed** — it
carries verbatim file contents and absolute home paths, and `.gitignore` refuses
`*.db` for that reason. To replay an older session from a pre-SQLx backup, copy
its rows into a database the current engine has migrated, rather than editing the
migration ledger:

```bash
# 1. Let the engine create and migrate an empty database.
mock-llm --db ~/.pluto/mock-replay.db --list      # exits: nothing to replay yet

# 2. Copy one session's rows across. The legacy `messages` columns match v1.
sqlite3 ~/.pluto/mock-replay.db "
  ATTACH DATABASE '/path/to/old.db' AS legacy;
  INSERT INTO messages SELECT * FROM legacy.messages WHERE session_id = '<id>';
  INSERT OR IGNORE INTO sessions SELECT * FROM legacy.sessions WHERE session_id = '<id>';
  DETACH DATABASE legacy;"

mock-llm --db ~/.pluto/mock-replay.db --list
```

`pluto-cli/tests/fixtures/recorded_session.json` is a curated, sanitized slice of
one such session — one turn per distinct call shape, covering every tool, with
machine paths and long prose stripped. That is what belongs in the repository;
the database is not.

For writing tests rather than exploring, `pluto-cli/tests/support/mock_llm.rs`
wraps this into a harness: script turns with `Turn::text(..).running(..)`, run
real Pluto with `Headless::new(&mock).run("prompt")`, and assert on the recorded
events. Each run is hermetic — its own workspace, state directory, and `HOME` —
so nothing depends on the developer's configuration. See the "Cost-free
end-to-end gate" section of `AGENTS.md`.

Recorded `bash` commands are rewritten to a harmless `echo` unless `--untamed`
is passed: replaying a session should not re-run its side effects against the
current tree. The call still happens, so the approval prompt and the sandbox are
still exercised. `--fixture <path>` reads turns from a JSON array instead of the
database, which is how the tests drive it deterministically.
