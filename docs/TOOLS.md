# Pluto Tools Reference

The base built-in tools are registered by `pluto_engine::tools::build_registry`.
`recall_result` is added by runtime construction because it needs the session's
history store. The [skill tools](#load_skill) exist only when a skill loaded;
[MCP servers](#tools-of-mcp-servers) add tools of their own.
Built-in agents have code-defined access: `build` receives every tool, while
`plan` receives `read_file`, `list_directory`, `search_files`, and
`recall_result` (and none of the shell, skill, or MCP tools). Custom agents
select tools with their `tools = "all" | "none" | [...]` setting, and child
agents receive only tools allowed by their own filter. In a tool-name list,
naming `"bash"` also allows its companions `bash_output` and `bash_kill`; each
companion can also be named alone without `"bash"`.

A successful `read_file`, `write_file`, or `edit_file` (including a preview) may
have nested `AGENTS.md` files appended to the result the model reads. The UI
shows the tool's own output only. See
[`[instructions]`](CONFIGURATION.md#instructions).

## `read_file`

Reads regular UTF-8 files. For a file outside the workspace, see
[Files outside the workspace](#files-outside-the-workspace). `absolute_path` is required.
Optional `start_line` and `end_line` are positive, one-based and inclusive;
`include_line_numbers` and `include_metadata` default to `false`. `force` is
accepted for compatibility but omitted from the tool schema.

An untruncated default read preserves the exact file contents. Ranged and
truncated reads contain complete lines only. When requested or required by
truncation, a JSON footer reports the SHA-256 digest, total and returned line
ranges, truncation, and the next line. Use `start_line`/`end_line` when a file
exceeds the configured output budget, or to look at one region of a large file.

Every read returns content. Whole-file reads and ranged reads that reach EOF
record the full-file digest in a per-session ledger keyed by canonical path;
truncated reads do not. Edits and appends carry a record forward only when it
matches the bytes they started from. The ledger only gates overwrites by
`write_file`.

## `recall_result`

Reads a stored tool result from the session making the call. `ref` is the
result row's reference, `r` followed by its numeric row id, such as `r1842`;
provider call ids are not references. The tool takes no session argument and
fails when there is no tool invocation context. A malformed reference, a
missing row, a row from another session, and a row that is not a tool result
all produce the same `no such result in this session` error. Store failures
remain distinct.

The response identifies the reference and tool, gives the total result size,
and says that it is text from the time of the call and files may have changed
since. Long results are returned in pages that fit `max_output_bytes`, including
the response header, next-offset line, and any untrusted-content wrapper. Pass
the number after `Next offset:` as the `offset` for the next page. Offsets count
characters, and a page never splits one. Joining the pages reproduces the stored
text. If the stored text holds MCP or web-search content, every page is inside a
marker with its original source. Text in which such a block is surrounded by
other words, such as an MCP error, is escaped and marked as a whole when it does
not fit on one page.

`recall_result` does not execute the original tool again, reread a file, attach
current nested `AGENTS.md` files, or record a file read, digest, or artifact. It
needs no approval. Recalling a file result does not count as reading that file
for a later `write_file` overwrite.

## `list_directory`

Lists directory entries. `absolute_path` is optional and
defaults to the workspace root; `max_depth` defaults to `1` and is capped at
`8`; `include_ignored` defaults to `false`.

The walk is sorted and, by default, skips dot-prefixed and git-ignored entries.
Directories are printed with a trailing `/`, files with a tab and their size in
bytes (`-` when unreadable). Output ends with a JSON summary reporting entry,
directory, and file counts plus whether the listing was truncated by the output
budget. Prefer one call with a larger `max_depth` over one call per level, and
prefer this over `bash("ls")` — shell listings never collapse in the transcript.

## `write_file`

Atomically mutates a regular UTF-8 file.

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
Overwriting an existing file requires a current session revision or a current
`expected_sha256`. A shell read such as `cat` does not record one; use
`read_file` or pass the current digest after `cat`.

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

Anchors are matched against the current file bytes. A missing or ambiguous
anchor is refused; a unique anchor can apply even when the file has not been
read or its recorded digest is stale. A successful edit reports when the file
changed since this session last read or wrote it. `expected_sha256`, when
supplied, must still match the bytes edited. The pre-image check and any ledger
carry-forward happen under the path's mutation lock, and staging rechecks the
same digest before commit.

For a `write_file` overwrite after a ranged read, `include_metadata: true`
records the full-file digest when the scan reaches EOF. Truncated reads return
their content but do not record a digest.

Line endings are canonicalized toward the file: on a consistently-CRLF file an
LF-anchored hunk still matches, and the file stays CRLF. Mixed files are matched
literally, since there is no convention to preserve.

A hunk that fails to match is classified rather than merely reported missing:
if `new_text` is already present exactly once the hunk is named as already
applied, and if `old_text` matches uniquely once whitespace is normalized the
error gives the line range and echoes what the file actually reads. Only when
neither holds does it fall back to a plain not-found. When a ledger record
exists, this rejection says whether the file changed since it was recorded.
Recovery is to read the file again and anchor on its current content. Prefer
the smallest unique `old_text`; large multi-line anchors are the usual cause
of a drift miss.

## Files outside the workspace

`read_file`, `list_directory`, and `search_files` read the workspace and the
[configured read roots](CONFIGURATION.md#access). `write_file` and `edit_file`
write in the workspace. For any other path they ask the user first:

| Where Pluto runs | `enabled_external_approvals = true` (default) | `false` |
|---|---|---|
| TUI | asks, also with `--yolo` or `auto_approve` | refuses |
| `pluto acp` | asks, also with `--yolo` or `auto_approve` | refuses |
| `pluto run` | refuses, also with `--yolo` or `auto_approve` | refuses |

Child agents follow the session they belong to. A refusal is a tool error, and
the turn continues.

The request shows each file or folder by its real path, with links resolved,
and the path the model wrote if that differs. It says whether the call reads,
creates, replaces, appends, or edits. A path with a space is quoted. Characters
that are invisible or change the reading order are escaped, and other characters
outside ASCII are named. In a small terminal some details are left out, and the
prompt says what is missing.

Every approval prompt in the TUI ignores keys for its first half second, so that
text you were typing does not answer it. `Esc` and `Ctrl+C` always work.

| Answer | Covers |
|---|---|
| Once | this call, for exactly the paths shown |
| For this session (reads only) | this call, and every later read of that file, or of that folder and everything inside it, by any agent of the session until the session closes |
| Reject | nothing; the model is told, and the turn continues |

- **A folder read covers everything inside the folder**, except credential files
  such as `~/.ssh` and Pluto's own data (`~/.pluto` and `~/.visor`). The result
  says that something may be missing. Without a known home directory, folders
  outside the workspace are refused.
- **A credential file or folder is read only if the request names it.** The
  request says that it holds credentials, and the answer covers that call only.
- **Pluto's own data is always refused**, without a question.
- **A write is asked for every time.** No session answer covers a write, and an
  answer for a read allows none.
- **No session answer is offered** for a credential path, for `/`, or for a
  folder that contains your home directory.
- **A session answer is not stored.** It ends with the session, so `/resume` and
  a restart ask again. `/permissions` does not list it.
- **The answer is for the file you saw.** If the path leads to another file by
  the time the call runs, the call is refused.
- An answer does not change what `bash` can reach.

If the model asks for several calls at once, one answer is for all of them, and
only answers that every call offers are shown. Paths with `..` are refused.
Platforms other than Unix refuse all files outside the workspace and the read
roots.

## `bash`

Runs a shell command. `execution` defaults to `"sandboxed"`: a configured
`[tools.sandbox_runner]` wins; otherwise Pluto probes a platform sandbox at
startup (`sandbox-exec` Seatbelt on macOS, `bwrap` on Linux) by running a no-op
through it and uses it when the probe succeeds. If neither backend is
available — an unsupported platform, a failed probe, or `sandbox = "off"` — a
sandboxed call asks the user to approve running on the host and then runs with
the user's full privileges. `execution = "host"` always requests that host
approval path directly.

Host approval pauses the interactive agent until the user answers for that exact
tool-call batch: allow once, allow for this session, allow for this workspace
for 8 hours, or deny. There is no silent sandbox-to-host fallback:
without a host grant the command does not run, and headless mode has no trusted
approval channel so it denies every host request (`--no-sandbox` forces the
unavailable-backend path). `sandbox = "off"` disables confinement entirely and
therefore always requires this approval path.

```toml
[tools]
# "auto" (default) confines when a backend is available; "off" forces ask-then-host.
sandbox = "auto"
```

The built-in policy is **filesystem confinement, not a jail**. Writes are
limited to the workspace, `/tmp`, and package-manager caches; reads of
credential paths (`~/.pluto`, `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/gh`,
`~/.docker`, `~/.kube`, `~/.netrc`, `~/.npmrc`, `~/.pypirc`,
`~/.git-credentials`, `~/.cargo/credentials*`) are denied even where the
containing directory is writable. **Network is allowed**, so dependency fetches
work and a command can still reach the internet with anything it can read.

The external runner is an argv-configured executable, not a shell template.
Pluto starts it in the workspace, removes configured provider credentials from
its process environment, and writes one JSON object to stdin before closing
stdin:

```json
{"protocol":"pluto.external-runner/v1","workspace":"/absolute/workspace","command":"cargo test"}
```

The runner must execute the command inside its container or sandbox. Its
stdout, stderr, and exit status become the foreground tool result. For a
foreground call Pluto bounds output and enforces `command_timeout_secs`,
killing the runner on timeout. For a background call `command_timeout_secs`
bounds only that stdin handshake (writing the JSON and closing stdin); a
runner that never reads stdin fails the job with status `failed` after that
deadline. The wire format is identical for foreground and background calls.
The runner remains responsible for terminating descendants inside its
boundary. A runner may wrap Docker, Podman, a VM, or a platform-native sandbox;
the protocol deliberately does not make the engine depend on one backend.

A sandbox denial reaches the model as an ordinary tool failure carrying the
operating system's message, which is what lets it retry with
`execution = "host"` and have the user decide.

### Arguments and foreground result

| Argument | Type | Default | Meaning |
|---|---|---|---|
| `command` | string | required | Shell command line to run |
| `execution` | `"sandboxed"` or `"host"` | `"sandboxed"` | Requested confinement or explicit host execution |
| `run_in_background` | boolean | `false` | Spawn a tracked background job and return immediately |
| `timeout_secs` | integer | omitted | Wall-clock limit in `1..=2_592_000` seconds; only valid with `run_in_background: true` |

Foreground `bash` runs under `command_timeout_secs` (`[tools]
command_timeout_secs`, default 120 seconds). Its success output keeps the
existing text format:

```text
exit_status: <status>
stdout:
<stdout>
stderr:
<stderr>
```

A nonzero foreground exit status is reported as a tool error carrying that
same report. Output is bounded with its head and tail preserved.

### Background start and policy

With `run_in_background: true`, `bash` uses the exact same sandbox/host
selection, `execution` modes, command-keyed grant (`grant_key` is keyed on
`command`), and host-approval flow as foreground `bash`. Argument validation
runs in `execution_requirement` before any host approval prompt:
`timeout_secs` without `run_in_background: true`, `0`, a value above
2,592,000 (30 days), or an unrepresentable deadline is an invalid-arguments
error.

When admitted, `bash` returns `ToolStatus::Ok` JSON immediately instead of
waiting for the command:

```json
{"task_id":"bg_0123456789abcdef0123456789abcdef","status":"running","mode":"background"}
```

Real `task_id` values have the form `bg_<32 lowercase hex>`. When
`timeout_secs` is omitted a background job has **no wall-clock timeout**;
`command_timeout_secs` still bounds the external-runner stdin handshake.
Prefer `run_in_background` over shell `&` or background operators: shell `&`
bypasses job tracking and active-job limits and can hold output pipes open.
Programs that call `setsid` to detach into a new session intentionally escape
the spawned process group and are not tracked by Pluto.

### Background lifetime

Background jobs belong to the live session runtime, not to the prompt turn or
subagent that spawned them. They never block on `Esc` and are not killed by the
`Esc` cancellation of the turn that started them.

| Event | Effect on background jobs |
|---|---|
| Prompt turn finishes and returns to `Idle` | Survive |
| `Esc` / `CancelRequested` cancels the starting turn | Survive |
| Turn faults or hits a budget stop | Survive |
| Spawning subagent finishes or is cancelled | Survive; jobs remain visible session-wide |
| `bash_kill` targets the job | Stop; status becomes `killed` |
| Per-call `timeout_secs` expires | Stop; status becomes `timed_out` |
| TUI quit or `/resume` (runtime rebuilt) | Admission closes and all jobs are killed/drained |
| ACP `Session::shutdown` | Admission closes and all jobs are killed/drained |
| `pluto run` exit | Headless shutdown kills and drains all jobs before exiting |
| Pluto process crash or restart | Never reattached or resumed; task IDs are runtime-local |

In headless `pluto run`, a model that needs background output MUST read or wait
for it with `bash_output` before finishing its final response, because exit
kills all remaining jobs.

### Background limits and process cleanup

- At most **8 active** jobs (`running` plus `cancelling`) may exist per session
  runtime. Starting a 9th fails with an error naming the active count and the
  running task IDs; Pluto never evicts or kills a running job to make room.
- Each job keeps a bounded **256 KiB byte ring per stream** (`stdout` and
  `stderr`). Bytes older than the ring's current start offset are overwritten
  and reported through `*_dropped_bytes`.
- At most **32 unpinned terminal jobs with no pending completion notice** are
  retained, and spawn admission refuses a new background job once **64 unpinned
  terminal jobs still have an undelivered completion notice** (read one with
  single-task `bash_output` or `bash_kill`, or let the next model turn deliver
  its notice, to free capacity). Jobs with pending or pinned notices are never
  evicted, so those notices are never silently dropped. Jobs already active
  (at most 8) can still finish concurrently and add at most 8 unpinned pending
  records. Pinned completion-notice batches are capped at 32 and exempt from
  eviction, and unpinned non-pending terminal retention adds up to 32 records.
  Steady state is about 40 records (roughly 20 MiB of ring buffers); the absolute
  record ceiling across all these buckets is 144 records. Each record also holds
  a bounded line buffer for the TUI detail view (200 lines of at most 512 bytes
  plus at most 2 KiB of unterminated line tails, budgeted at about 112 KiB per
  record). With every ring and line buffer completely full, total buffer memory
  stays under 90 MiB.
- On Unix, cancellation and termination signals target the child's process
  group (`-pgid`, created with `process_group(0)`). On non-Unix platforms Pluto
  kills the child process (`kill_on_drop` / `start_kill`), so descendant-tree
  cleanup is weaker. External-runner jobs inside a container still rely on the
  runner for cleanup inside that container's boundary.

### TUI background process view

While background jobs are active, Pluto shows a single volatile indicator above
the composer (`• N background jobs active · /bg to view`) when no modal or palette
is in front. It never enters transcript scrollback.

Run `/bg` (typed or from the command palette) to open the background job list:

- List keys: `↑`/`↓` move selection, `Enter` opens the highlighted job's detail
  view, `x` requests a graceful stop (`SIGTERM`, escalating to `SIGKILL` after 3s),
  `X` force-kills immediately, and `Esc` closes the view.
- Detail view shows `Status`, `Runtime` (frozen once the job exits), the full
  command, and a rounded `Output` box with the last 10 output lines (up to 10 in a
  tall window, fewer on short terminals). Each line carries its elapsed-seconds
  prefix and has terminal escape/control characters stripped.
- Detail keys: `←` returns to the list, `x` gracefully stops, `X` force-kills,
  and `Enter`/`Space`/`Esc` closes the view back to the transcript.

Opening or watching `/bg` is read-only: it does not require host approval, does
not consume pending model completion notices, and never inserts tool results or
messages into model history. Stopping a job from the view uses the same worker
kill path as `bash_kill`, so it follows normal terminal-status, `Progress`, and
completion-notice rules. Closing the view with `Esc` closes only the overlay and
never cancels a running model turn or background jobs.

### Example: start and wait

Start a long test run (tool arguments to `bash`):

```json
{
  "command": "cargo test --workspace",
  "run_in_background": true,
  "timeout_secs": 1800
}
```

Read `task_id` from the returned JSON, then wait up to 30 seconds for new
output or completion:

```json
{
  "task_id": "bg_0123456789abcdef0123456789abcdef",
  "wait_secs": 30
}
```

If the response is still `running`, pass the returned `next_stdout_offset` and
`next_stderr_offset` on the next `bash_output` call to continue incrementally.

## `bash_output`

Lists retained background jobs or returns one job's status and output slices.
`bash_output` is registered by default, has `WriteCapability::ReadOnly` for
workspace files, and declares `ExecutionRequirement::Sandboxed`: it never
asks for host approval, never spawns a process, and accepts only a Pluto
`task_id`, never a raw OS PID. Agents with `bash` in a `ToolFilter::Subset` also
get `bash_output` and `bash_kill`; either companion can also be allowed on its
own.

| Argument | Type | Default | Meaning |
|---|---|---|---|
| `task_id` | string | omitted | `bg_<32 lowercase hex>`; omit to list retained jobs |
| `stdout_offset` | integer | omitted | Raw byte offset in `stdout`; omit for the newest fitting tail. Requires `task_id` |
| `stderr_offset` | integer | omitted | Raw byte offset in `stderr`; omit for the newest fitting tail. Requires `task_id` |
| `max_bytes` | integer | omitted | Total raw byte budget across `stdout` and `stderr` (default `min(32768, remaining envelope budget)`); `0` is allowed. List mode defaults to the policy output budget |
| `wait_secs` | integer | `0` | Wait up to `0..=60` seconds for exit or new output. Requires `task_id` |

Passing `stdout_offset`, `stderr_offset`, or `wait_secs` without `task_id` is an
`InvalidArguments` error. `wait_secs` above 60 is also `InvalidArguments` and is
never silently clamped.

### List mode (no `task_id`)

List mode returns every retained job considered for the budget, newest spawn
first, with no cursor parameter:

```json
{
  "tasks": [
    {
      "task_id": "bg_0123456789abcdef0123456789abcdef",
      "status": "running",
      "owner": "root",
      "command_preview": "cargo test --workspace",
      "elapsed_ms": 1250
    }
  ],
  "total_count": 1,
  "returned_count": 1
}
```

Each entry has `task_id`, `status`, `owner` (`"root"` or the subagent ID), a
control-stripped `command_preview` of at most 60 bytes, `elapsed_ms`, and
optional `exit_code` and `signal` (omitted when absent). `total_count` is the
number of retained jobs before budget trimming and `returned_count` is the
number in `tasks`. In list mode `max_bytes` caps the serialized result budget
subject to the minimum list envelope. If the minimal list envelope exceeds
`[tools] max_output_bytes`, list mode returns a tool error.

### Single-task mode (`task_id` given)

The response is one **flat** JSON object. Stream fields sit at the top level —
there are no nested `stdout` or `stderr` objects:

```json
{
  "task_id": "bg_0123456789abcdef0123456789abcdef",
  "status": "running",
  "owner": "root",
  "command_preview": "cargo test --workspace",
  "elapsed_ms": 45210,
  "wait_timed_out": false,
  "stdout": "...running tests...",
  "stderr": "",
  "stdout_start_offset": 1024,
  "stderr_start_offset": 0,
  "next_stdout_offset": 2048,
  "next_stderr_offset": 0,
  "stdout_has_more": false,
  "stderr_has_more": false,
  "stdout_dropped_bytes": 0,
  "stderr_dropped_bytes": 0,
  "stdout_oldest_available_offset": 0,
  "stderr_oldest_available_offset": 0
}
```

Top-level fields are `task_id`, `status`, `owner` (`"root"` or subagent ID),
control-stripped `command_preview` (at most 120 bytes), `elapsed_ms`,
`wait_timed_out`, and the stream fields listed below. Optional fields appear
only when present:

- `finished_elapsed_ms` — milliseconds from spawn to terminal state.
- `exit_code` — process exit code, when reported.
- `signal` — terminating Unix signal, when applicable.
- `detail` — bounded failure detail (at most 512 bytes) for `failed` jobs.

| Stream field suffix (`stdout_*` / `stderr_*`) | Meaning |
|---|---|
| `stdout` / `stderr` | Lossy UTF-8 string decoded from the raw byte slice returned |
| `*_start_offset` | Raw offset where the returned slice began |
| `next_*_offset` | `*_start_offset` plus the raw byte count returned (before UTF-8 lossy conversion) |
| `*_has_more` | `true` when `next_*_offset` is less than the stream's current end offset |
| `*_dropped_bytes` | For an explicit offset older than retained ring start, `ring_start - requested_offset`; `0` for an omitted tail |
| `*_oldest_available_offset` | Oldest raw byte offset still retained in that stream's ring |

For incremental follow-ups, pass the previous response's `next_stdout_offset`
and `next_stderr_offset` as `stdout_offset` and `stderr_offset`. Offsets can be
set independently per stream. When an explicit offset precedes the retained
ring start, reading starts at `*_oldest_available_offset` and
`*_dropped_bytes` records how many bytes were missed. An omitted offset returns
the newest slice that fits the budget; `*_start_offset` shows where that
returned slice began so earlier retained bytes can still be read explicitly.
`max_bytes: 0` returns empty strings with valid offsets and metadata.

The serialized JSON envelope is binary-searched to fit
`[tools] max_output_bytes` even when that limit is as small as 256 bytes (and
`max_bytes` further caps total raw bytes). If the minimal envelope alone
exceeds `max_output_bytes`, `bash_output` returns a tool error.

With `wait_secs` greater than 0, the call waits until the job reaches a
terminal state, new stream bytes arrive after the call's baseline, or the
wait deadline expires. It returns immediately if the job is already terminal
or an explicit offset already has unread bytes. Reaching the deadline returns
the current snapshot with `wait_timed_out: true`; this is a successful result,
not an error. `wait_secs` defaults to `0`, which never waits.

Status values:

| `status` | Meaning |
|---|---|
| `running` | Job is running |
| `cancelling` | Graceful kill started; job is in its 3-second grace period |
| `exited` | Process exited normally, with exit code 0 or nonzero |
| `killed` | Stopped by `bash_kill` or session/runtime shutdown |
| `timed_out` | Exceeded the per-call `timeout_secs` |
| `failed` | Runner handshake, stream-read, or other infrastructure failure; see `detail` |

A normal exit with a nonzero code has status `exited` and is data in a
successful `bash_output` result, not a tool error. Calling single-task
`bash_output` with an explicit `task_id` and receiving a terminal state clears
that job's pending model completion notice. List mode does not clear notices.

## `bash_kill`

Stops one background job by its `task_id`. Like `bash_output`, it is registered
by default, has `WriteCapability::ReadOnly` for workspace files, declares
`ExecutionRequirement::Sandboxed` (never asks for host approval), spawns no
process itself, and never accepts a raw OS PID.

| Argument | Type | Default | Meaning |
|---|---|---|---|
| `task_id` | string | required | Background job ID (`bg_<32 lowercase hex>`) |
| `force` | boolean | `false` | Send `SIGKILL` immediately instead of graceful termination first |

On Unix, the default graceful kill sends `SIGTERM` to the job's process group
and schedules `SIGKILL` after a fixed 3-second grace deadline. Repeating a
gentle `bash_kill` never extends that deadline. Escalation timers live in the
session manager's job worker, not in the `bash_kill` tool future, so cancelling
the `bash_kill` call or pressing `Esc` does not stop escalation. With
`force: true`, Pluto escalates to `SIGKILL` immediately. On non-Unix platforms
termination kills the child process, with weaker descendant cleanup.

`bash_kill` waits up to 10 seconds for terminal state. If the job is still
nonterminal after 10 seconds, it returns the current status with
`already_terminal: false`; escalation in the job worker continues. Killing a
job that was already terminal when the call arrived is idempotent and returns
`already_terminal: true`. A malformed or unknown `task_id` returns a tool error
suggesting `bash_output` without `task_id` to list retained jobs.

The result is JSON with `task_id`, `status`, `already_terminal`, and optional
`exit_code` and `signal`:

```json
{
  "task_id": "bg_0123456789abcdef0123456789abcdef",
  "status": "killed",
  "already_terminal": false,
  "signal": 9
}
```

Once a single-task `bash_kill` observes terminal state it clears that job's
pending model completion notice.

## `load_skill`

Registered only when at least one [skill](CONFIGURATION.md#skills) loaded.
Read-only, and no approval.

| Argument | Notes |
|---|---|
| `name` | a skill in the system message's `<available_skills>` list |

It returns the instructions and the bundled file list as they were read at
startup, never from disk, with the skill's source and directory. An unknown name
is an error that offers up to five close names. `&`, `<`, and `>` are escaped,
and the result says so.

The result fits `max_output_bytes`. Longer instructions are cut at a line break
when possible, and the result names the line of `SKILL.md` where the rest
starts.

## `read_skill_file`

Registered with `load_skill`.

| Argument | Default | Notes |
|---|---|---|
| `name` | required | the skill |
| `path` | required | relative to the skill directory; `SKILL.md` is allowed |
| `start_line` | 1 | 1 to 100000 |
| `max_lines` | 200 | at most 2000 |

It reads the file as it is on disk now, so it can differ from what `load_skill`
returns. The result fits `max_output_bytes` and says where to continue. A line
too long for one result is cut and marked. A returned line over 256 KiB, or one
that is not UTF-8, is an error.

The path must stay inside the skill directory: no absolute path, no `..`, no
link that leads out, regular files only. A protected path is refused, except
under `~/.pluto/skills`. These reads count for nothing in the read and revision
record, and attach no `AGENTS.md`.

## Tools of MCP servers

A tool of a server from [`[mcp]`](CONFIGURATION.md#mcp), `.mcp.json`, or an ACP
session request is called
`mcp__<server>__<tool>`. Characters that model providers refuse become `_`, and a
name over 64 bytes is cut and ends in a digest. If a name is already taken, the
tool is left out with a warning. The registered names stay the same for the
whole session.

`build` has these tools, and `plan` never does. A custom agent gets them with
`tools = "all"` or a [pattern](AGENTS_AUTHORING.md#tools-of-mcp-servers). A
subagent uses the servers of its parent and the session's loading mode. In
`direct` mode, each request includes the definitions the agent may use, as
before.

In `on_demand` mode, an agent sees `find_mcp_tools` and `call_mcp_tool` when its
filter admits at least one registered MCP tool. It does not need to list these
helpers. The system message lists only admitted server and tool names and gives
the fixed instructions for using the helpers. Server descriptions and schemas
stay out of the system message.

`find_mcp_tools` searches the admitted tools' names and descriptions locally;
it does not contact a server or ask for approval. Exact names rank first, then
word matches. It returns up to eight whole definitions that fit the output
limit, with each definition inside
`<untrusted_external_content source="mcp:<server>:<tool>">`. It also lists the
names of other matches.

`call_mcp_tool` takes a registered MCP name and an object of arguments. Pluto
rewrites an allowed call to `mcp__<server>__<tool>` as soon as the completed
model call arrives. The normal filter, approval, event, history, and dispatch
paths then see that real name and those arguments. The approval prompt shows the
server, the server's tool name, and the arguments. A real MCP name already in
history can also be called directly. For the helper, Pluto checks that the
arguments are an object and include the schema's required top-level fields
before asking for approval; the server validates the rest. An invalid or
unavailable helper target returns a tool error without calling another tool.

**Approval.** Every call asks, also when a subagent makes it. One answer covers
one call. There is no answer for the session or the workspace. The prompt shows
the server, the name the server uses for the tool, and the arguments with sorted
keys. Longer arguments are cut after 4 KiB, and the prompt says how much is
missing. What a server says about its own tools, such as "read-only", changes
nothing.

`--yolo`, `/yolo`, and `approval = "auto_approve"` approve these calls. Without
them `pluto run` denies every call at once.

An approved call runs in the server, outside Pluto's sandbox. The rules for paths
and files do not apply to it. For a server at a URL, the arguments leave your
machine if the server is elsewhere. A call is sent once. Pluto does not send it
again after a failure.

**Result.** The model gets the text inside
`<untrusted_external_content source="mcp:<server>:<tool>">`. `&`, `<`, and `>` in
it are escaped, so a server cannot end the tag. A note replaces images, audio,
and other binary content. The result fits `max_output_bytes` and says if it was
cut. If the tool reports an error, the result says that too.

A call that takes longer than `tool_timeout_secs` fails, and the server is told to
stop it. The same happens if you cancel the turn. The server may have done the
work anyway. The next call works as usual.

| Limit | Value |
|---|---|
| Name of a tool, as the server spells it | 256 bytes |
| Description of a tool | 4 KiB, then cut |
| Input schema of a tool | 64 KiB |
| Definitions of one server | 1 MiB |
| Tools a server may list | 10,000, on at most 100 pages |
| One message of a server | 16 MiB |

Every request repeats the definitions. So together they take at most a quarter of
the model's window, and never more than half of what the history could use. Tools
that do not fit are left out with a warning. A server with large definitions takes
no room from one with small ones.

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
id and parsed arguments retained by the engine, and the options the engine
offers for that call:

- `allow_once` — authorize only that call;
- `allow_session` — remember the grant for this ACP session;
- `allow_workspace` — remember the grant for this workspace for 8 hours;
- `deny` — return a tool error to the model while sibling calls continue.

For [files outside the workspace](#files-outside-the-workspace), the title names
the tool, the action, and every real path. The name of each option says what the
option covers, and the content and the locations repeat it at length. A write
offers `allow_once` and `deny`; a read may also offer `allow_session`.
Cancelling the turn or closing the connection denies an open request.

For a [tool of an MCP server](#tools-of-mcp-servers), the title names the tool and
the server, and the content shows the arguments. The options are `allow_once` and
`deny`.

Permission responses are scoped to the originating session, the assistant
message that made the call, the request id, and the call id. Unknown options,
cancelled permission requests, and transport errors deny the call. An option
that the call was not offered refuses it and remembers nothing. ACP sessions do
not inherit session grants from other sessions or from the TUI. Workspace grants
apply to every session in the workspace.

A background `bash` call (`run_in_background: true`) uses the same permission
flow as a foreground call with the same `execution` mode. The ACP request's raw
arguments include `"run_in_background": true` (and `timeout_secs` when
supplied), and grants remain keyed on `command`. `bash_output` and `bash_kill`
declare `ExecutionRequirement::Sandboxed`, so they never emit an ACP
permission request.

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
does not supply the model configuration. Zed can forward stdio and HTTP MCP
servers and additional directories to Pluto; text prompts and file links into
the workspace or additional directories also work. Enable Zed's MCP forwarding
to send those session inputs; see [ACP session inputs](CONFIGURATION.md#acp-session-inputs)
for the supported values and their behavior.

Smoke-test the connection by selecting `pluto` in Zed's agent panel, opening a
project, and sending a short prompt. A tool requiring host access should show
Zed's permission prompt. If the agent does not appear or a turn fails, run
Zed's `dev: open acp logs` command and inspect the initialize/session frames.

## Runtime limits

`ExecutionPolicy` controls command timeout (foreground `bash` and the
background runner stdin handshake), tool output size, excluded environment
variables, and the maximum final file size. The file-size limit
defaults to 16 MiB and can be configured with `[runtime].max_file_bytes`,
`pluto run --max-file-bytes`, or the Harbor agent's `max_file_bytes` kwarg.

Existing paths are canonicalized before access. Write targets canonicalize the
nearest existing ancestor. Both are rejected if they escape the workspace, and
mutation targets are revalidated immediately before persistence.

```toml
[tools]
max_output_bytes = 65536
# Bounds foreground bash commands and the background runner stdin handshake.
command_timeout_secs = 120

[tools.sandbox_runner]
executable = "/path/to/pluto-sandbox-runner"
args = ["--profile", "coding-agent"]

[runtime]
max_file_bytes = 16777216
```

`command_timeout_secs` does not bound the lifetime of a background `bash` job;
set per-call `timeout_secs` for that. Background job manager defaults are 8
active jobs, 32 retained unpinned non-pending terminal jobs, a 64-job cap on
unpinned jobs awaiting completion notice, and 256 KiB per-stream byte rings.
`max_output_bytes` also bounds each serialized `bash_output` and `bash_kill`
result.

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
