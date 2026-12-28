# Background shell commands


## Status

Implemented on branch `bg_shell`; moved to `docs/plans/done/` per `AGENTS.md`.
Authoritative user and architecture documentation lives in `docs/TOOLS.md`,
`docs/CONFIGURATION.md`, `docs/AGENTS_AUTHORING.md`, and `docs/ARCHITECTURE.md`.

Final implementation notes beyond the original design text:

- `run_loop` itself awaits a bounded `drain_within` on normal exit in addition to
  the root-only drop guard (`close_admission` on abort/error); TUI session, ACP
  session, and headless `shutdown_actor` also close admission early and drain.
- Terminal eviction skips both `notice_pinned` and `notice_pending` jobs so
  undelivered notices are never silently dropped; `bash_output` terminal reads and
  `bash_kill` terminal observations clear `notice_pending` and immediately run
  eviction so the unpinned non-pending retention bound stays tight.
- Root nonblocking `Progress` observer is installed in `runtime.rs`
  (`install_background_observer`) for both interactive and headless runtimes so
  child `AgentRunner`s sharing the manager never overwrite the root observer.
- `deliver_background_command_notices` persists via transactional
  `history_store.save_messages` and marks notices delivered only after
  persistence succeeds.

## Status

**In progress.** Revised after two independent read-only reviews (an internal
subagent review and an external Codex session review of this file) and
code-level verification of their findings. All blockers and simplification
notes from both reviews are folded into this document.

The original proposal had five defects that must not be reintroduced:

1. A lock gap between inserting a job and calling `TaskTracker::spawn` raced
   shutdown; `TaskTracker` has no abort-all API; workers holding `Arc` to the
   manager `Inner` would prevent `Inner::drop`; an aborted worker could leave a
   job `running` forever and leak one of its 8 concurrency slots.
2. `bash_output` waits cloned a `watch` receiver without establishing a seen
   baseline under the job lock and risked resetting sleep deadlines on wakes.
3. Tail-only `next_offset` hid retained bytes skipped by tail truncation, and
   `from_utf8_lossy` plus JSON escaping made the `max_output_bytes` bound wrong
   (policy permits `max_output_bytes` as low as 256 bytes, `tools/context.rs:53`).
4. Reusing `AgentEvent::Progress` as-is would call `Screen::on_progress` →
   `settle_live_region()` → `settle_and_cement()` → `cement_live()`, which lacks
   `cement_live_prefix`'s `has_unresolved_rail` guard and can cement unresolved
   `•` rows or split open code fences/tables. ACP `send_notice` reuses
   `assistant_message_id`, which resets only in `end_turn`, so an idle `Progress`
   notice would share a message ID with the next answer and mid-turn `Progress`
   would inject `[pluto] …` into model text (`pluto-acp/src/event_map.rs:371`,
   `:903-905`, `:936-941`; `pluto-cli/src/ui/screen/agent.rs:354`,
   `pluto-cli/src/ui/transcript.rs:295-378`, `:395-405`).
5. Kill escalation was not specified to run during the external-runner stdin
   handshake; repeated graceful kills could starve SIGKILL; reader I/O errors,
   non-Unix `Child` killing, and terminal-cause races were underspecified.

A note on blocker 1's mechanism from the review: tokio-util's `TaskTracker`
`add_task` increments the counter even after `close()`. The real race is the
window between releasing the manager mutex after map insert and registering on
the tracker while `close_admission` closes and observes `wait()` complete. The
fix below registers on the tracker inside the same mutex critical section and
keeps per-job `AbortHandle`s.

The external Codex review found three further issues, resolved in this revision:

1. Constructing `JobExitGuard` inside the worker `async` block missed an abort
   or drop before the future's first poll (the guard never existed). The guard
   is now constructed synchronously in `spawn` before `tracker.spawn` and moved
   into the future object; its `Drop` touches only `JobShared` atomics and never
   locks the manager map or calls callbacks.
2. Teardown reaped the leader, waited up to 500 ms for readers, then signalled
   `-pgid`, and `close_admission` also signalled stored PGIDs independently of
   worker cleanup — allowing signals to a reused PGID. All group signals now go
   through one per-job `GroupController` mutex/phase machine, and post-exit
   SIGKILL is only sent while pipes prove the group still has open pipe holders
   (otherwise clean pipe EOF means we disarm without signalling an empty group).
3. Notice batching released the map lock before `save_messages`, so concurrent
   completions could evict a captured job and the notice would name an unknown
   ID. Selected jobs are now `notice_pinned` in the map until persistence
   succeeds or fails, are exempt from eviction while pinned, and remain
   queryable by `bash_output`; the hard bound is `max_running + retained_finished
   + 32` records (~36 MiB of rings worst case).

## Goal and chosen semantics

Give the model a way to run long shell commands and scripts in the background,
receive a stable `task_id` immediately, inspect output without blocking or
optionally waiting for new output/exit, and stop the whole process group on
demand.

Background jobs are **session-runtime scoped**, not prompt-turn owned:

| Event | Effect on background jobs |
|---|---|
| Prompt turn reaches `Idle` (`PromptTurnComplete`) | Keep running |
| `Esc` / `CancelRequested` cancelling an active turn | Keep running |
| Turn fault or budget exhaustion | Keep running |
| Spawning subagent finishes or is cancelled | Keep running (root can still list/read/kill them) |
| Model calls `bash_kill` (or explicit `timeout_secs` elapses) | Stop process group; record terminal state |
| TUI quit, `/new`, `/resume` (runtime replacement) | Stop and drain; never reattach |
| ACP `Session::shutdown` | Stop and drain |
| `pluto run` exit (including normal turn completion) | Stop and drain before process exit |
| Pluto process crash or restart | Jobs do not survive as tracked tasks; no reattach |

Root and subagent `ExecutionContext` values share one manager handle (`Arc`);
`.child()` clones that handle while keeping read/plan/artifact ledgers and
`MutationSupervisor` isolated. `ctx.writer_id()` records provenance (`Root` or
`Subagent(id)`), never model input.

Deliberate non-goals for v1:

- Persisting or reattaching to jobs across Pluto process exit/restart, or across
  a different `RuntimeSession`.
- Interactive stdin feeding, PTY allocation, or terminal resize of jobs. Stdin
  stays null for shell commands, or carries the one-shot external-runner JSON
  request.
- Starting a model request automatically when a job exits while the root is
  `Idle`.
- A dedicated background-task modal or statusline segment.
- Changes to the `AgentState` FSM, SQLite migrations, or the
  `pluto.external-runner/v1` wire format.
- `docs/ROADMAP.md`'s `Agent::spawn_background_worker()` item, which concerns
  background agent orchestration rather than shell process lifetimes.

## Architecture and ownership

Execution flow (all job tasks are owned by the session manager, never by
`TurnState`'s `ExecutingTools` map):

1. Model calls `bash` with `run_in_background: true`. It passes through the
   unchanged `ToolFilter`, `execution_requirement`, `grant_key`, host-approval
   and sandbox gate in `ToolRegistry::execute_invocation` (`tools/mod.rs:532`).
2. `BashTool` prepares the process with the exact same helper used by foreground
   `bash`, then calls a synchronous manager `spawn` function. That function has
   no `.await` points: under one manager mutex it checks admission/capacity,
   spawns the child, inserts the job, spawns the tracked worker on `TaskTracker`,
   stores the worker `AbortHandle`, and releases the lock.
3. `BashTool` returns `ToolOutput` immediately with the `bg_…` ID. Normal
   `spawn_tool_task` persistence (`agent/runner/tasks.rs:768`) writes the `Tool`
   result and the FSM proceeds normally.
4. The worker task owns `Child`, the Unix process-group guard, and the pipes for
   the job's whole life. It drains stdout/stderr concurrently into bounded byte
   rings, bumps a per-job `watch` revision, and runs one kill/exit/timeout state
   machine. Workers hold `Weak<ManagerInner>` (upgraded only briefly) plus
   `Arc<JobShared>`; they never hold `Arc<ManagerInner>` for their lifetime.
5. On terminal transition the worker records `finished_seq` and sets an atomic
   `notice_pending` flag (unless shutdown is in progress), bumps `watch`, and
   invokes the non-blocking `Progress` observer installed on the root manager.
6. Root actor notice hooks persist pending notices as bounded `Role::System`
   messages in one transactional `save_messages` call before `spawn_llm_task`,
   clearing flags only after persistence succeeds.
7. Shutdown hosts and a root-only `run_loop` RAII guard call
   `close_admission()`, which synchronously stops process groups and closes
   worker admission, followed by bounded `drain_within`.

## Model-facing contract

### Names, types, and registry

Wire-name constants live with the tool implementations and `Named::name()`
returns the matching constant so names cannot drift:

- `BASH = "bash"`
- `BASH_OUTPUT = "bash_output"`
- `BASH_KILL = "bash_kill"`
- `BASH_COMPANION_TOOLS: [&str; 2] = [BASH_OUTPUT, BASH_KILL]`

All three tools are stateless unit structs registered in `build_base_registry`
(`tools/mod.rs:634`), so `build_registry()` and `build_registry_with_web_search`
both include them. All mutable state lives in `ExecutionContext`'s
`BackgroundCommandManager`.

`BackgroundTaskId` in `pluto-engine/src/identity.rs` is a validated newtype:
`bg_` followed by exactly 32 lowercase hex characters from 16 random bytes
(`MAX_BACKGROUND_TASK_ID_BYTES = 35`). It implements `FromStr`, `TryFrom<String>`,
`TryFrom<&str>`, `Display`, `AsRef<str>`, `Serialize`/`Deserialize`, and value
traits; generator is `pub(crate)`. Follow `SubagentId`'s pattern.

Companion permission and write semantics:

- Both companions use the default `execution_requirement` (`Sandboxed`), so
  inspecting or stopping an already-approved background process never asks for
  host approval again. They never spawn a process.
- Both keep default `WriteCapability::ReadOnly` (`WriteCapability` describes
  workspace file mutation, `tools/mod.rs:385`); `bash` stays `Untracked`.
- Tools accept **only** `task_id`, never an OS PID, so `bash_kill` cannot be used
  to signal arbitrary host processes.

### Errors and status values

Manager domain errors use a `thiserror` enum `BackgroundCommandError`
(`AdmissionClosed`, `TooManyRunning { active, max }`, `InvalidTaskId`,
`UnknownTask`, `InvalidArgument(&'static str)`, `Spawn`/`Handshake`/`Io`
variants with bounded context). `Tool::execute` maps argument validation
failures to `ToolError::InvalidArguments` and runtime failures to
`anyhow`-converted `ToolError` (the documented `tools/` exception in root
`AGENTS.md`).

`BackgroundTaskStatus` is a closed enum serialized `snake_case` and matched
exhaustively:

- `running` — spawned, process group active.
- `cancelling` — graceful kill issued, SIGTERM grace in progress.
- `exited` — child exited normally with any code (0 or nonzero, carried in
  `exit_code`). Nonzero exit is data in a successful `ToolOutput`, not a tool
  error.
- `killed` — terminated by `bash_kill` or session shutdown (SIGTERM/SIGKILL).
- `timed_out` — per-call background `timeout_secs` elapsed; group SIGKILLed.
- `failed` — infrastructure failure (runner handshake/write failure, reader
  I/O failure or panic, premature worker exit); bounded `detail` explains.

`BackgroundLimits` is a small validating value struct with production defaults
and `#[cfg(test)]` overrides for fast tests; v1 adds no new TOML section:

| Limit | Default | Notes |
|---|---|---|
| `max_running` | 8 | Counts `running` and `cancelling` jobs together |
| `retained_finished` | 32 | Only terminal records evicted; max map size 40 |
| `stream_ring_bytes` | 256 KiB | Per stdout/stderr ring per job; ~20 MiB steady, <=36 MiB peak with pinned notices |
| `kill_grace` | 3 s | SIGTERM to SIGKILL escalation, tests use ~150 ms |
| `post_exit_reader_drain` | 500 ms | Reader drain grace after shell exit |
| `bash_kill_wait_timeout` | 10 s | Bounded caller-side wait in `bash_kill` |
| `max_wait_secs` | 60 | Maximum `bash_output.wait_secs` |
| `min_timeout_secs` / `max_timeout_secs` | 1 / 2,592,000 | Per-job `timeout_secs` range (max 30 days) |
| `default_output_cap` | 32 KiB | Default raw-byte total for `bash_output` |

### `bash` changes

`BashArgs` gains:

- `run_in_background: bool` (`#[serde(default)]`).
- `timeout_secs: Option<u64>` (`#[serde(default)]`), documented as accepted only
  with `run_in_background: true`, range `1..=2_592_000`, and no default wall-clock
  limit for background jobs.

Semantic argument validation (reject `timeout_secs` when
`run_in_background == false`, `timeout_secs == 0`, values above max, and
`Instant::now().checked_add` overflow) MUST run in **both**
`execution_requirement` and `execute`. Validating in `execution_requirement`
prevents prompting the user for host approval on an invalid call.

`execution_requirement` and `grant_key` otherwise stay unchanged: `execution` is
absent from `grant_key` and the `ApprovalReason` already encodes the mode; the
same applies to `run_in_background` and `timeout_secs`. Foreground output format
(`exit_status: …\nstdout:\n…\nstderr:\n…`), timeout error string, and bounded
head/tail collection stay byte-for-byte unchanged.

`BashTool::description` and schema docs MUST state:

- With `run_in_background: true`, `bash` returns `task_id` immediately, runs
  without a default wall-clock timeout (optional `timeout_secs`), survives turn
  completion and `Esc`, and stops on `bash_kill` or session shutdown.
- Use `bash_output` to list/poll/wait and `bash_kill` to stop.
- Prefer `run_in_background: true` over shell `&` in a foreground command: shell
  `&` bypasses tracking and limits and can leave pipe-holding descendants.
- Jobs track the spawned shell's process group; processes deliberately detached
  with `setsid` escape that group.
- Keep the existing conditional sandbox honesty and `read_file`/`search_files`
  instructions, and change the unconditional phrase `"execution is time-bounded"`
  (`bash.rs:130`) to say foreground execution is time-bounded.

Background spawn success is `ToolStatus::Ok` with compact JSON:

```json
{"task_id":"bg_<32 hex>","status":"running","mode":"background"}
```

### Shared process preparation

Extract `bash.rs:189-268` into `pub(crate)` `prepare_shell_command` used by both
foreground and background paths. It returns the configured
`tokio::process::Command`, `through_runner: bool`, and optional serialized
`RunnerRequest` bytes, and MUST:

- Match `SandboxBackend` exhaustively with no sandbox-to-host fallback. Refuse
  `SandboxBackend::Unavailable` with `Sandboxed` and `BashExecution::Host` unless
  `grant.is_host_approved()`.
- Set `current_dir(ctx.workspace_root())`, `stdout`/`stderr` piped,
  `kill_on_drop(true)`, `stdin(Stdio::null())` for non-runner commands (piped for
  external runner), and `env_remove` for every live
  `policy.excluded_environment()` name.
- Set Unix `process_group(0)`.
- Keep `RunnerRequest` protocol `"pluto.external-runner/v1"` with `workspace` and
  `command` unchanged.

`ProcessGroupGuard` stays Unix-substantive (signals negative PGID, `disarm(self)`
cancels Drop SIGKILL; Drop SIGKILLs only an armed guard for a PGID this child
created with `process_group(0)`). On non-Unix it is a minimal no-op stub while the
worker owns `Child` and uses `child.kill()`/`start_kill()` plus `kill_on_drop(true)`;
document the weaker descendant cleanup outside Unix.

### `bash_output`

Arguments:

| Field | Type | Default | Rules |
|---|---|---|---|
| `task_id` | string or null | omitted | Omit to list jobs; validate with `BackgroundTaskId` when present |
| `stdout_offset` | integer or null | omitted | Only valid with `task_id`; raw byte offset |
| `stderr_offset` | integer or null | omitted | Only valid with `task_id`; raw byte offset |
| `max_bytes` | integer or null | budget-derived | Total raw bytes across both streams; `0` is allowed |
| `wait_secs` | integer or null | `0` | Only valid with `task_id`; `0..=60`; `> 60` is `InvalidArguments`, never clamped |

Supplying `stdout_offset`, `stderr_offset`, or `wait_secs` without `task_id` MUST
return `ToolError::InvalidArguments`. Unknown or malformed `task_id` errors with
fixed text explaining IDs are runtime-local, never OS PIDs, and terminal jobs are
retained up to 32 entries (suggest calling `bash_output` without `task_id`).

Status/snapshot fields (all `Option` fields use
`#[serde(skip_serializing_if = "Option::is_none")]`, compact `serde_json::to_vec`):

- Top level: `task_id`, `status`, `owner` (`"root"` or subagent ID string),
  `command_preview` (control/ANSI-stripped, <=120 bytes, for the model/UI here;
  **never** placed in `Role::System` notices), `elapsed_ms` (number),
  `finished_elapsed_ms` (optional number), `exit_code` (optional integer),
  `signal` (optional integer, Unix `ExitStatusExt::signal()`), `detail` (optional
  bounded string), `wait_timed_out` (bool).
- Per stream (`stdout_` and `stderr_` prefixes):
  - `start_offset`: raw byte offset of the first returned byte.
  - `next_offset = start_offset + raw_slice.len()` computed from **raw bytes**
    before `from_utf8_lossy`, never from the lossy string length.
  - `has_more = next_offset < current_end_offset`.
  - `dropped_bytes`: for explicit offsets, `ring_start.saturating_sub(requested)`;
    `0` for omitted-offset tail requests.
  - `oldest_available_offset`: current `ring_start` (`end_offset - retained_len`).
    Because streams start at byte 0, this is also total bytes evicted from offset
    0. Returning both `start_offset` and `oldest_available_offset` lets a caller
    explicitly request skipped retained prefix bytes after a tail read.

Cursor selection rules:

- Each stream tracks `end_offset` (total raw bytes ever appended) and ring
  contents `ring_start..end_offset` (`ring_start = end_offset - retained_len`).
- Explicit `offset`: slice from `clamp(requested, ring_start, end_offset)`.
- Omitted `offset` (tail): slice of the last `selected_len` bytes ending at
  `end_offset` (`start_offset = end_offset - selected_len`).
- With `max_bytes = 0`: raw slice length is `0`, `next_offset = start_offset`
  (where tail `start_offset = end_offset` and explicit `start_offset` is the
  clamped request), `has_more = next_offset < end_offset`. With explicit offsets
  and `max_bytes = 0`, unread-byte checks still treat `requested < end_offset`
  as having unread data.

Serialized budget algorithm (MUST hold for `max_output_bytes` down to 256):

1. Serialize the minimal response (empty `stdout`/`stderr` and fixed metadata)
   with `serde_json::to_vec` and measure its exact byte length. If that minimal
   envelope alone exceeds `ctx.policy().max_output_bytes()`, return a `ToolError`
   explaining configured `max_output_bytes` is too small for `bash_output`.
2. Default `max_bytes = min(32 KiB, budget_remaining_after_minimal_envelope)`;
   cap caller `max_bytes` to `budget_remaining_after_minimal_envelope` (`0`
   allowed).
3. Initial raw slice allocation: `stdout_share = max_bytes / 2`,
   `stderr_share = max_bytes - stdout_share`. Unused bytes from one stream's
   available slice are given to the other stream deterministically.
4. Binary-search raw slice lengths (keeping `start_offset` fixed and trimming
   slice ends) until the compact serialized response fits `max_output_bytes`.
   Compute `next_offset` and `has_more` from the accepted raw lengths.

List mode (`task_id` omitted):

- Returns all currently retained jobs (at most `max_running + retained_finished`,
  40 with defaults) ordered newest spawn sequence first; no cursor parameter.
- Each entry is a compact summary (`task_id`, `status`, `exit_code`/`signal` when
  present, bounded preview <=60 bytes, `elapsed_ms`). Include `total_count` and
  `returned_count`.
- Fit serialized entries by binary-searching the prefix count within the JSON
  budget (minimal-envelope `ToolError` fallback applies). List mode MUST NOT
  clear `notice_pending`.

Wait loop (race-free `watch` baseline):

1. Clone `Arc<JobShared>` for `task_id` and release the map lock.
2. Lock job state. Subscribe `let mut rx = job.watch_tx.subscribe();` and mark
   the current version seen via `drop(rx.borrow_and_update());` **while holding
   the job lock**. Read `baseline_stdout_end`, `baseline_stderr_end`, terminal
   status, and compute the candidate initial response under that lock.
3. Immediate return conditions under lock: `wait_secs == 0`, job already
   terminal, or explicit offsets were supplied with unread bytes initially
   (`requested < end_offset` on either stream).
4. Otherwise compute `deadline` once (`Instant::now() + wait_secs`, checked) and
   loop with `tokio::select!` on `rx.changed()` and
   `tokio::time::sleep_until(deadline)`:
   - On `Ok(())` from `changed()`: lock job state, test predicate (terminal OR
     `end_stdout > baseline_stdout_end || end_stderr > baseline_stderr_end`).
     Snapshot and return if met; otherwise unlock and keep looping until the
     same fixed `deadline` (never restart a relative sleep).
   - On `Err` from `changed()` (channel closed): lock, snapshot, return `Ok`.
   - On `sleep_until` completion: lock, snapshot with `wait_timed_out =
     !is_terminal`, return `Ok`.
5. Never hold a job/map mutex guard or a `watch::Ref` across `.await`. Dropping
   or aborting the `bash_output` future drops only its local receiver clone and
   never touches the job.

Clearing notices: only a **single-task** (`task_id` supplied) `bash_output` or
`bash_kill` that returns a terminal snapshot clears that job's `notice_pending`
atomic flag. Never clear on list mode or nonterminal results.

### `bash_kill`

Arguments: `task_id: String` (required), `force: bool` (default `false`).

Behavior:

- Capture `already_terminal` under job lock, then signal the worker through a
  synchronous `tokio::sync::watch` kill channel (`send_replace`, non-blocking).
  `KillMode` is ordered `Graceful < Force`; if sending fails because the channel
  closed, lock job state and return the idempotent terminal result if terminal,
  else return `ToolError` stating the worker exited unexpectedly. Never ignore a
  failed send.
- Await terminal state using the same baseline-safe `watch` loop pattern bounded
  by one fixed `bash_kill_wait_timeout` (10 s) `sleep_until` deadline.
- Return compact JSON `{task_id, status, exit_code, signal, already_terminal}`.
  Already-terminal jobs return immediately with `already_terminal: true`.
- If the 10 s caller wait expires while the job is still nonterminal (e.g. an
  uninterruptible kernel wait), return a `ToolError` stating termination is
  still pending and can be retried; worker escalation continues regardless of
  the caller future.
- Aborting the `bash_kill` future MUST NOT affect escalation: SIGTERM/SIGKILL
  timers and group signals live entirely in the worker task.

### Worker supervision and kill/exit correctness

Kill signal channel is `tokio::sync::watch` carrying `Option<KillMode>` (or an
equivalent state with monotonic rank) plus the manager-wide
`shutdown_token: tokio_util::sync::CancellationToken`.

One worker `select!` supervision loop MUST cover every phase: external-runner
stdin write, `child.wait()`, SIGTERM grace, post-exit reader drain, and optional
`timeout_secs` timer. No phase may `await` a child future without also selecting
on kill, shutdown token, and applicable deadlines.

Phase rules:

- **External-runner handshake:** write the versioned payload and `shutdown()`
  stdin inside `select!` against `kill_rx.changed()`, `shutdown_token.cancelled()`,
  and `sleep(command_timeout)` (the handshake bound). Handshake timeout or
  write failure kills the group and records `failed`. Kill or shutdown interrupts
  a non-reading runner immediately rather than waiting for `command_timeout`.
- **Graceful vs Force escalation:** first `Graceful` records
  `kill_deadline = Instant::now() + kill_grace` once. Repeated `Graceful` signals
  never move or extend that deadline. `Force` immediately cancels grace and
  triggers SIGKILL. Grace waits use `sleep_until(fixed_deadline)` inside `select!`
  that still observes `kill_rx` (`Force` upgrade), `child.wait()`, and
  `shutdown_token`. Status becomes `cancelling` when Graceful starts and kill was
  not already terminal.
- **Optional `timeout_secs`:** computes one fixed `Instant` at registration;
  on expiry records cause `TimedOut` and SIGKILLs the group immediately (matching
  foreground timeout SIGKILL behavior).
- **First terminal cause wins:** store terminal cause once in `JobShared`. A
  concurrent natural exit and kill race resolves to the first cause recorded
  under the lock; a later signal never relabels `exited` as `killed` or vice
  versa. `bash_kill` observes that same cause.
- **Reader tasks:** stdout and stderr readers run on separate `tokio::spawn`
  tasks wrapped in `tokio_util::task::AbortOnDropHandle` (the `rt` feature of
  `tokio-util` is already enabled). Readers loop `reader.read(&mut chunk).await`,
  append under a short ring lock, release, then bump `watch` revision via
  `send_modify`. Worker monitors reader `JoinHandle` results: any `Err(io)`
  or reader panic initiates group SIGKILL and records cause `Failed` with bounded
  detail. Never `let _ =` a join result.
- **Teardown order on terminal cause:**
  1. Ensure child is reaped (`child.wait()`, or after SIGKILL).
  2. On normal exit give readers up to `post_exit_reader_drain` (500 ms); on kill/
     timeout/failure abort reader handles promptly. After the grace, abort any
     readers still blocked on pipes held open by descendants.
  3. Group signalling and disarm go through `GroupController` (below). On normal
     exit, if readers all reached clean EOF within the grace period, disarm
     without another group signal; if grace expired with readers still pending,
     pipes prove group members still hold write FDs, so call
     `GroupController::kill_final()` before aborting remaining readers.
  4. Under job lock record final `status`, `exit_code`, `signal`, `finished` time
     and cause (only if cause not already stored), bump `watch` revision, and set
     `notice_pending` + `finished_seq` via atomics (unless shutdown closed
     admission). Release locks before invoking the non-blocking observer.
- **Non-Unix fallback:** worker owns `Child` and calls `child.kill().await` /
  `start_kill()` plus relies on `kill_on_drop(true)`; `ProcessGroupGuard` is a
  no-op stub there.

Worker RAII exit guard (`JobExitGuard`):

- Constructed **synchronously in `spawn` before `tracker.spawn`** and moved into
  the worker future (bound as `let _guard = guard;`), so dropping the task future
  before its first poll still drops the guard. Local stack guard also covers any
  panic/abort between construction and spawn. Its fields are only `Arc<JobShared>`,
  the shared `Arc<AtomicU64>` sequence counter, and a shared `Arc<AtomicBool>`
  admission-open flag — never a `Mutex` on the manager map.
- Drop is synchronous and never panics (poison-tolerant job lock). If job is
  still nonterminal it records `killed` when `!admission_open.load(...)` else
  `failed` with fixed bounded detail, assigns `finished_seq` from the sequence
  counter, sets `notice_pending` (if admission still open), and bumps `watch`
  revision. It never touches the map mutex or calls observer callbacks, so it is
  deadlock-safe even when dropped inside `spawn`'s critical section.

Unified group signalling (`GroupController`):

- One `Arc<GroupController>` per job owns `pgid` (Unix), a poison-tolerant
  `Mutex<GroupPhase>` (`Running`, `Terminating`, `FinalKilled`, `Disarmed`), and
  the OS process-group kill primitive. No code outside `GroupController` ever
  calls `libc::kill` on a job PGID.
- `graceful_term()` under lock: only from `Running` sends SIGTERM to `-pgid` and
  sets `Terminating`; `Terminating` repeats return `true` without re-sending or
  extending deadlines. `kill_final()` under lock: if phase is `FinalKilled` or
  `Disarmed`, returns `false` without signalling; otherwise sets `FinalKilled`
  and sends SIGKILL to `-pgid` once. `disarm_clean()` under lock: transitions to
  `Disarmed`.
- Worker owns a `WorkerGroupToken` wrapping `Arc<GroupController>` (held by the
  worker task, not inside `JobShared`, so it drops with the worker task on
  abort/panic). Its `Drop` calls `group.on_worker_drop()` which under the same
  lock sends SIGKILL only if phase is neither `FinalKilled` nor `Disarmed` and
  marks `FinalKilled`.
- `close_admission` cancels `shutdown_token` and sends `Force` on kill channels
  (waking workers immediately into `GroupController::kill_final()`). Only
  `drain_within` timeout fallback and `Inner::drop` emergency cleanup also call
  `group.kill_final()` — through the same mutex, never raw `libc::kill`.
- Non-Unix `GroupController` has no raw PID/PGID Drop signals; workers own `Child`
  directly and use `child.kill().await`/`start_kill()` plus `kill_on_drop(true)`.

### Cancellation-atomic manager `spawn`

Synchronous `fn`, zero `.await` points. Fallible serialization and `Command`
construction can run before taking the lock; then under one manager mutex:

1. Check `admission_closed`; count nonterminal (`running` + `cancelling`) jobs and
   reject `>= max_running` with an error naming active count and current task IDs.
2. `command.spawn()`, take stdout/stderr (missing pipes drop `Child` and guard
   kills group), construct `Arc<JobShared>` with rings, `watch` channels, kill
   state, and `AbortHandle` slot.
3. Insert `Arc<JobShared>` into the manager map, construct `JobExitGuard`
   synchronously, call `tracker.spawn(worker_with_moved_guard)` **while still
   holding the manager mutex**, and store `join_handle.abort_handle()` in
   `JobShared` before releasing the lock.

Holding this non-async mutex across synchronous `command.spawn()` and
`tracker.spawn()` is safe: neither awaits, and workers never hold locks across
`.await` or block synchronously on manager mutex completion in a way that
deadlocks (a worker briefly waiting for the mutex simply starts after `spawn`
returns). This closes the insert-vs-close race atomically with `close_admission`.

`TaskTracker` is used for `drain_within`'s `tracker.wait()` observation; per-job
`AbortHandle`s stored in `JobShared` provide hard-abort capability because
`TaskTracker` has no abort-all API.

### Ring buffer

Fixed-capacity circular byte storage (`Vec<u8>` ring indices or `VecDeque<u8>`)
that never allocates past `stream_ring_bytes` after construction:

- Tracks `head` index, `len`, and absolute logical `start` offset; writes drop
  oldest bytes when full and advance `start` and total `end` accordingly.
- Slices by raw byte range `[clamped_from, clamped_to)` and copies out raw `Vec<u8>`
  before UTF-8 conversion (`String::from_utf8_lossy` at the serialization edge
  only).
- Custom `Debug` reports capacity and retained byte counts, never bytes.

## Notices to the model (`Role::System`) and user `Progress` events

### Per-job `notice_pending` flags (simplification over a VecDeque)

Because `retained_finished = 32` caps terminal records in the map, pending
notices need no `VecDeque`, coalescing, overflow counter, or requeue logic:

- Store `notice_pending: AtomicBool`, `notice_pinned: AtomicBool`, and
  `finished_seq: AtomicU64` on `JobShared`, plus a shared `Arc<AtomicU64>`
  sequence counter and a shared `Arc<AtomicBool>` `admission_open` flag on
  `JobShared` (cloned from `ManagerInner` at spawn, so workers update atomics
  without upgrading `Weak`).
- At terminal recording: assign `finished_seq = seq_counter.fetch_add(1)` and set
  `notice_pending = true` unless admission is closed. On `close_admission`, set
  `admission_open = false` and clear `notice_pending` flags.
- Eviction runs on insertion and on terminal transitions to enforce the unpinned
  retention target (`retained_finished` non-pinned terminal records plus active
  jobs), and NEVER evicts a job with `notice_pinned == true`. Consequently pinned
  jobs remain in the map and are still found by `bash_output` while their notice
  is being persisted. Hard map bound under concurrent pinned delivery is
  `max_running + retained_finished + MAX_NOTICE_BATCH` (8 + 32 + 32 = 72 records;
  <=36 MiB of ring bytes worst case; <=40 records / ~20 MiB steady state).
- Atomic flags also avoid lock-ordering rules between map mutex and job mutexes.

Manager notice API:

- `prepare_notice_batch(&self, limit: usize) -> Vec<(BackgroundTaskId, u64, Message)>`:
  under map lock collect `Arc<JobShared>` values with `notice_pending == true`
  and `notice_pinned == false`, sort by `finished_seq`, take at most `limit`
  (32), set `notice_pinned = true` on those selected jobs while still holding
  map lock, then release map lock before building bounded (<1 KiB each)
  `Role::System` messages with only `task_id` and engine-authored status/exit
  code, e.g.:
  `"Background command bg_… finished (status: exited, exit_code: 0). Call bash_output with this task_id to inspect output."`
  No command text. `tool_call_id`/`tool_calls`/`reasoning`/`tool_status` are
  `None`/empty, matching `PendingCompletionNotice::message` (`store/mod.rs:807`).
- `complete_notice_batch(&self, batch: &[(BackgroundTaskId, u64)], delivered: bool)`:
  under map lock clear `notice_pinned` on every listed job still in the map, and
  if `delivered` also clear `notice_pending` (only when `finished_seq` still
  matches), then run unpinned eviction to restore the unpinned retention bound.
  On `delivered == false` unpinned jobs may be evicted; jobs that stayed pinned
  remained in the map throughout persistence.

Persistence rules:

- Only the root actor delivers notices (`self.one_run.is_none()`), so there is a
  single batch in flight at a time.
- Persist via `history_store.save_messages(session_id, &messages).await`. Verified:
  `History` implements `HistoryStore` (`history.rs:562`), `AgentRunner` holds
  `Arc<History>`, `actor.rs` imports the trait, and SQLite `save_messages` uses
  one transaction without touching `agent_states` (`store/sqlite.rs:1916-1953`).
- On `Ok`, call `complete_notice_batch(&batch, true)`. On `Err`, call
  `complete_notice_batch(&batch, false)` (unpins them and leaves `notice_pending`
  set for any still in map), emit `tracing::warn!(%error, count = …, …)` without
  content, and continue the model request. Retry on the next notice hook.
- `close_admission()` clears flags and suppresses notice delivery during
  shutdown.

Notice hook call sites (reuse existing subagent notice points, `actor.rs`):

1. Accepted root prompt in `process_protocol` (`actor.rs:311-316`), after
   `self.one_run.is_none()` check and before `record_prompt`, so history order is
   `[notices, user prompt]`.
2. `dispatch_transition` `starting_llm` branch (`actor.rs:1509-1517`) when
   `!input_is_prompt`, inside `self.one_run.is_none()`, before constructing and
   spawning `spawn_llm_task`.

Both run before `spawn_llm_task` is spawned (`spawn_llm_task` loads and compacts
history inside its task) and only when prior tool calls are reconciled
(`starting_llm` implies pending set empty; new prompt runs after
`settle_unreconciled`), so a `Role::System` row cannot split an assistant
`tool_calls` message from its `Role::Tool` replies.

### User-facing `Progress` observer and required TUI/ACP fixes

Observer installation:

- Manager stores a callback slot (`RwLock<Option<Arc<dyn Fn(AgentEvent) + Send + Sync>>>`,
  or equivalent) with a `&self` setter.
- Install it **once** on the root manager in `runtime::build` and
  `build_headless` (`runtime.rs:836`, `runtime.rs:713`) using `event_tx.clone()`.
  Do not install on child contexts (they share the same manager `Arc`).
- Callback does non-blocking `event_tx.try_send(AgentEvent::Progress(message))`:
  on `Full` log `tracing::warn!` (event dropped rather than blocking worker); on
  `Closed` log at `debug`. Never `.await` a send in a worker or call the observer
  from `Drop`.
- Emit at most one `Progress` per job on terminal transition and never after
  `close_admission`. Format: bounded, control/ANSI-stripped preview (<=120
  bytes) plus status/exit code, e.g. `Background command bg_… exited (code 0): …`.
- Never emit `AgentEvent::Notice` (terminal in TUI and headless) and never emit
  `ToolResult` for job IDs (breaks batch pending accounting). No new
  `AgentEvent` variant and no `docs/pluto.events.*` schema change (`progress` is
  already in v5).

Required TUI fix (`pluto-cli/src/ui/screen/agent.rs` and `ui/transcript.rs`):

- Change `Screen::on_progress` so it does NOT unconditionally call
  `settle_live_region()`. `Progress` is nonterminal and must not freeze live
  content:
  - If `transcript.has_unresolved_rail()` or live content is `Activity`,
    `Spinner`, `ToolCallPreparation`, or `WaitingChildren`: leave `live`
    completely untouched and append only the cemented bounded notice. If
    `Transcript::cement`/`cement_railed` would touch `live`, add a small
    `Transcript::cement_beside_live` helper that appends to the cemented stream
    without reading or mutating `live` and verify watermark/repaint invariants.
  - If live content is `Markdown`: use `cement_live_prefix()` only when a
    paragraph boundary exists (it never splits an open fence/table); otherwise
    leave `live` untouched. Then append the bounded notice without ending turn,
    clearing busy, or resetting the reasoning clock.
- Because `on_progress` is shared by context-trim progress messages, this fixes
  a real existing hazard rather than adding string-based special cases.

Required ACP fix (`pluto-acp/src/event_map.rs`):

- Keep `AgentEvent::Progress(progress)` nonterminal, but route it to a new
  `send_fresh_progress_notice(&mut self, text: String)` instead of `send_notice`:
  sends `SessionUpdate::AgentMessageChunk` containing `format!("[pluto] {text}")`
  with a fresh `fresh_message_id()` for that notice chunk.
- Must leave `self.assistant_message_id`, `self.thought_message_id`,
  `session.complete_turn`, and the active prompt slot untouched. Do not change
  other `send_notice` callers' IDs in this feature (avoid widening scope).

Headless `Progress` handling (`headless.rs:672`) already records
`EventData::Progress` and continues without terminating the run. `Progress`
emitted after headless's `PromptTurnComplete` may not be recorded before teardown;
that is expected, and headless shutdown still kills the jobs.

## Lifecycle, `ToolFilter`, subagents, and shutdown

### `ToolFilter` and subagent exposure

In `ToolFilter::is_allowed` (`pluto-engine/src/agent/spec.rs:30`) for
`Subset(names)`: allow `bash_output` and `bash_kill` when `"bash"` is listed, and
also allow each explicitly when named by itself. Use one exported constant array
/helper from `tools` so `spec.rs` does not hardcode separate string literals.

Why: arbitrary `bash` already subsumes reading its processes' output and killing
them. One predicate keeps `schemas_matching`, `capability_snapshot`,
`validate_model_tool_calls`, `child_tools`, and `exposed_tool_names` consistent
with no runner parsing of `bash` args. `validate_configuration` (`runner/mod.rs:538`)
checks explicit subset entries exist in the registry, which all three do.

Consequences to pin in tests:

- Built-in `plan` (`read_file`, `list_directory`, `search_files`) gets none of
  the three bash tools.
- `child_tools` (`runtime.rs:448`) excludes only `is_subagent_tool`, so
  `bash_output`/`bash_kill` flow to subagents according to the same
  `authored_filter.is_allowed` rule, and share the tool `Arc`s while `.child()`
  supplies the shared manager.
- Jobs spawned by a subagent survive that subagent's own completion or
  cancellation (the subagent's `MutationSupervisor` does not own them) and remain
  listable/readable/killable by root and later turns with `owner` provenance.

### Shutdown and `Drop` contract

Manager API:

- `close_admission(&self)` — synchronous, idempotent, callable outside async:
  - Under manager mutex: set `admission_closed = true`, call `tracker.close()`,
    and cancel `shutdown_token`. Clear `notice_pending` flags.
  - Outside lock: synchronously send SIGKILL to nonterminal Unix process groups
    from `JobShared` PGIDs (treat `ESRCH` as already gone; log other failures with
    `tracing::warn!`, never panic) and on non-Unix `send_replace(Some(Force))` on
    each kill channel so workers call `child.kill()`. Also abort or let workers
    observe exit via their `select!` loop.
  - Session shutdown therefore kills processes **synchronously** rather than
    relying on worker scheduling before a host's 500 ms actor-join timeout.
  - `close_admission` is never called on `CancelRequested`, `expire_budget`,
    `turn.halt`, `Faulted`, or subagent turn completion.
- `drain_within(&self, timeout: Duration) -> BackgroundDrain` where
  `BackgroundDrain { Settled, StillRunning }` mirrors `MutationDrain`:
  - Requires/calls `close_admission()`.
  - `tokio::time::timeout(remaining, tracker.wait()).await`.
  - On timeout: call `.abort()` on every remaining nonterminal job's stored
    `AbortHandle` and return `StillRunning` (workers' `JobExitGuard` and drop
    guards still run on abort). Return `Settled` only when `tracker.wait()`
    actually completes.
- `Drop` for `ManagerInner` — non-async, no Tokio runtime calls: set closed flag,
  `tracker.close()`, cancel `shutdown_token`, and SIGKILL remaining Unix PGIDs.
  Workers hold `Weak<ManagerInner>` so they never delay `Inner::drop`.

Call sites:

1. **Root actor RAII guard and explicit shutdown**
   (`pluto-engine/src/agent/runner/actor.rs`):
   - Define a small `RootBackgroundGuard` (or manager guard struct) stored in
     `run_loop` when `self.one_run.is_none()`, constructed before fallible
     initialization so early `?`/`Err` exits (`actor.rs:88-137`), `ChannelClosed`
     errors, `unwind_infrastructure_failure`, loop break, and task abort all run
     `close_admission()` on Drop.
   - In `handle_control` `ShutdownRequested` (`actor.rs:1167`) for root, also call
     `close_admission()` early before child/mutation cleanup.
   - Keep `AgentRunner::shutdown()` (`runner/mod.rs:356`) signal-only. Engine
     tests MUST join the actor task handle (or call `RuntimeSession::shutdown`)
     before asserting process death; never treat `runner.shutdown().await`
     returning as proof that processes are gone.
2. **TUI `RuntimeSession::shutdown`** (`pluto-cli/src/runtime/session.rs:259`):
   - Call `close_admission()` as the first statement of `shutdown`, before
     `subagents.shutdown_all` and `runner.shutdown()`. Note `RuntimeSession`
     already runs on quit and `/new`/`/resume` via `event_loop.rs:619` and
     `bootstrap.rs`.
   - After the task join/abort pass and child drains, call `drain_within` with
     `MUTATION_DRAIN_TIMEOUT` (5 s) alongside `mutations().settle_within`.
   - Add `pub background: BackgroundDrain` to `ShutdownReport`; update `Default`,
     `all_clean()` (`&& self.background == BackgroundDrain::Settled`), doc
     comments, and every `ShutdownReport` literal in tests; log a warning on
     `StillRunning`.
3. **ACP `Session::shutdown`** (`pluto-acp/src/session.rs:473`):
   - Call `close_admission()` at entry before child `shutdown_all` and
     `runner.shutdown()`.
   - Call `drain_within` after the `acp-engine` task join and retained child
     drain, before `forwarder_stop.cancel()`, logging non-settled outcomes like
     existing mutation drain warnings. `AcpState::shutdown` already calls
     `session.shutdown()` for loaded sessions.
4. **Headless `pluto run` shutdown** (`pluto-cli/src/runtime/headless.rs`):
   - Headless builds a `RuntimeSession` (`:485`) but tears down via its own
     `shutdown_actor` helper (`:1347`) and does NOT rely on
     `RuntimeSession::shutdown` on the normal path.
   - Call `close_admission()` before `runner.shutdown()` (`:1412`) and
     `drain_within` after the actor join/abort pass (`:1415-1420`) and before
     final diff/mutation drain checks (`:1444`).
   - Document in `docs/TOOLS.md` that a headless model wanting background results
     MUST use `bash_output` with `wait_secs` inside the run, since run exit kills
     remaining background jobs.

## File-by-file implementation steps

### Step 1 — Engine primitives and shared process helper

- `pluto-engine/src/identity.rs`: add `BackgroundTaskId` and unit tests.
- `pluto-engine/src/tools/bash.rs`:
  - Extract `prepare_shell_command` from `execute`; keep foreground execution
    semantics unchanged; make Unix `ProcessGroupGuard` support `signal_group` /
    `kill_group` and `disarm(self)` with minimal non-Unix stub.
  - Add `BashArgs` fields, early validation in `execution_requirement`, branch to
    `ctx.background_commands().spawn(...)` in `execute`, schema docs and
    description updates (foreground-only `time-bounded` wording).
- New `pluto-engine/src/tools/background.rs`:
  - Manager, `JobShared`, `RingBuffer`, worker supervision loop, `JobExitGuard`,
    `BackgroundCommandManager` (`Clone`, manual redacting `Debug`), `BackgroundDrain`,
    `BackgroundLimits`, error enum, `BashOutputTool`, `BashKillTool`, wire-name
    constants, and `is_bash_companion_tool` helper.
  - Strict encapsulation (private fields, `new()` constructors), poison-tolerant
    locks, `thiserror` manager errors, no `unwrap`/`expect`/`let _ =` in
    production paths, no lock guards held across `.await`.
- `pluto-engine/src/tools/context.rs`: add `background` field, initialize in
  `with_policy`, share handle in `child()`, add `background_commands()` getter,
  extend child isolation test.
- `pluto-engine/src/tools/mod.rs`: `pub mod background;`, re-export public
  manager types needed by callers, add `BashOutputTool` and `BashKillTool` to
  `build_base_registry`. Update/add schema and approval-key registry tests
  (only `bash` requires approval among the three; companion probes in
  `every_approval_requiring_tool_produces_a_grant_key` still only need `"bash"`,
  or loop explicitly if matching by behavior).
- `pluto-engine/src/agent/spec.rs`: `ToolFilter::is_allowed` companion rule +
  rustdoc.

### Step 2 — Actor notices, lifecycle guard, and root observer

- `pluto-engine/src/agent/runner/actor.rs` (and small private helper in
  `agent/runner/` or `runner/subagent.rs` style if cleaner):
  - Root-only `close_admission` RAII guard in `run_loop` + early close on root
    `ShutdownRequested`.
  - Notice delivery helper called at the two `actor.rs` notice hook points
    (`:311-316` and `:1509-1517` for `!input_is_prompt`) for `one_run.is_none()`,
    persisting before `spawn_llm_task` via `save_messages` and acknowledging on
    success only.
- `pluto-engine/src/runtime.rs`: install the single non-blocking `Progress`
  observer on the root `ExecutionContext`'s manager in both `build` and
  `build_headless`.

### Step 3 — Host shutdown, TUI/ACP presentation, and docs

- `pluto-cli/src/runtime/session.rs`: `close_admission` at start, `drain_within`
  after task join, `ShutdownReport.background` + `all_clean` + tests.
- `pluto-acp/src/session.rs`: `close_admission` at start, `drain_within` after
  engine join, before forwarder stop.
- `pluto-cli/src/runtime/headless.rs`: wire into `shutdown_actor` (not just
  `RuntimeSession::shutdown`).
- `pluto-cli/src/ui/screen/agent.rs` and `pluto-cli/src/ui/transcript.rs`: fix
  `on_progress` so it never cements unresolved rails or partial Markdown fences
  or ends turn; add `cement_beside_live` if needed.
- `pluto-acp/src/event_map.rs`: route `Progress` through fresh-ID
  `send_fresh_progress_notice`.
- `pluto-cli/src/ui/toolview.rs`: add `KnownTool::BashOutput`, `KnownTool::BashKill`
  and update every exhaustive match (`preparation_label`,
  `running_activity_summary`, `call_class`, `call_verb`/label, `call_identity`,
  tests). Companions use `CallClass::Opaque` with `"Checking background task"` /
  `"Checked background task"` and `"Stopping background task"` / `"Stopped
  background task"` so they do not fold into `"Ran N commands"`. `call_identity`
  for companions uses `keys: &["task_id"]`, `default: Some("background jobs")`.
  Show a `"background"` scope/badge on `run_in_background: true` `bash` rows while
  keeping `shell_command` extraction unchanged. Render companion results with
  existing `Body::Opaque` (bounded lines) or a light parsed-status headline—do
  not add a new `Body` variant. `every_known_tool_exists_in_the_engine_registry`
  covers all three because all three are in `build_registry`.
- `pluto-cli/src/ui/components/approval.rs`: add `background: bool` to
  `CommandDetails` (literal JSON boolean `true` only) and render
  `"Runs in background: survives turn completion and Esc; stopped when this Pluto session closes."`
  in `render_approval` next to cwd/command. Update `command_details_*` tests.
- Check `pluto-cli/src/ui/profile.rs`, `ui/bench.rs`, and `benches/commands.rs`
  for `KnownTool::iter()` or exhaustive label expectations; classification adds
  two O(1) match arms with no new recurring hot-path allocation. State profiler
  impact explicitly in handoff.
- Documentation updates:
  - `docs/TOOLS.md`: rewrite/update `## bash` for `run_in_background`, `timeout_secs`
    (`1..=2_592_000`), foreground vs background `command_timeout_secs`, full
    lifetime table, caps and ring budgets, cursor/tail/wait semantics, external
    runner behavior (same v1 request on stdin; runner still responsible for
    descendants inside its container; handshake timeout enforced), and `bash`
    implying companion tools. Add `## bash_output` and `## bash_kill` sections
    with field tables and examples. Note ACP permission payloads carry
    `run_in_background` and companions never request host approval.
  - `docs/AGENTS_AUTHORING.md`: document `tools = ["bash"]` implicit companions and
    explicit-only `bash_output` grants.
  - `docs/ARCHITECTURE.md`: add `background.rs` to the component map and a
    verified subsection under tool dispatch covering session-runtime vs FSM
    ownership, `.child()` sharing, worker-owned process groups and RAII slot
    safety, `notice_pending` delivery, `Progress` contract, and shutdown order.
  - `docs/CONFIGURATION.md`: update `command_timeout_secs` row description to
    foreground `bash` and the background external-runner stdin handshake.

## Tests and verification

General rules from root and `pluto-cli` `AGENTS.md` apply:

- Drive real entry points (registry, `AgentRunner`, `UiState::reduce`, ACP event
  mapper, `Headless`), never supply the value whose use is under test.
- Put an outer `tokio::time::timeout` around every real-process test.
- Synchronize with readiness marker files and 40 ms polling, never fixed startup
  sleeps. Use process-group liveness checks or non-zombie state.
- For process-death assertions do not rely solely on `kill(pid, 0)`, which
  succeeds for unreaped zombies: assert heartbeat/file side effects stop
  changing or process state is gone/zombie-reaped within a bound.

### Engine unit tests (`bash.rs`, `background.rs`, `context.rs`, `mod.rs`, `spec.rs`, `identity.rs`)

- `BackgroundTaskId` generation shape, uniqueness, `TryFrom`/`FromStr`/serde
  round-trip and rejection of wrong prefix, uppercase hex, bad length, non-hex.
- Ring capacity stays <= configured bytes under megabytes of writes; explicit
  `dropped_bytes` exact; tail `start_offset` lets caller read skipped retained
  prefix; multi-byte UTF-8 split across chunks and slice boundaries keeps
  `next_offset` in raw bytes (not lossy string length).
- `bash_output` JSON budget with heavy quotes/backslashes/control chars:
  - `max_output_bytes` = 256 exercises minimal-envelope `ToolError` vs compact
    fitting case;
  - 4 KiB and 64 KiB always produce valid JSON within `max_output_bytes`;
  - `next_offset = start_offset + raw_slice.len()`, `has_more` accurate;
  - `max_bytes = 0` and deterministic stdout/stderr split tested.
- List mode: newest spawn order, <=40 summaries, `total_count`/`returned_count`
  fit budget, never clears `notice_pending`; single-task terminal `bash_output`
  clears only that job's flag.
- `execution_requirement` rejects `timeout_secs` with `run_in_background=false`,
  `0`, `> 2_592_000` with `InvalidArguments` before approval; valid background
  call still requires same sandbox/host requirement as foreground and has same
  `grant_key`. Foreground `BashTool` existing tests pass unchanged.
- Background `sleep 0.3` under `ExecutionPolicy` `command_timeout` = 100 ms exits
  0 with full output (proves foreground timeout no longer bounds background).
- Kill supervision:
  - `trap '' TERM` script escalates to SIGKILL after injected short `kill_grace`
    and kills same-group grandchild (`#[cfg(unix)]`).
  - Repeated `Graceful` calls do not extend the first deadline.
  - `force` preempts an in-progress grace wait.
  - First terminal cause wins (kill racing natural exit does not overwrite an
    already-recorded cause).
  - Aborting the `bash_kill` caller future mid-wait still results in group death.
  - Already-terminal `bash_kill` is idempotent (`already_terminal: true`).
- `bash_output` wait:
  - write happens between subscription points — baseline test proves no missed
    wakeup;
  - explicit offsets with unread bytes return immediately even with `wait_secs`;
  - tail mode wakes on post-baseline new bytes or terminal state;
  - `wait_secs > 60` and `wait_secs` without `task_id` return `InvalidArguments`;
  - `wait_secs` timeout returns `wait_timed_out: true` and `status: running`;
  - aborting a waiting `bash_output` future leaves job running and manager locks
    usable.
- Worker abort and panic simulation:
  - abort worker via its stored `AbortHandle` **before its first poll** (abort
    synchronously right after `spawn` returns without yielding to the task) as
    well as mid-run: pre-constructed `JobExitGuard` marks terminal `failed` (or
    `killed` if shutdown), wakes a waiting `bash_output`, and frees a
    `max_running` slot so a new spawn succeeds;
  - set `max_running = 1` in test limits to prove capacity is not leaked.
- Pinned notice vs eviction: block `save_messages` via test barrier after
  `prepare_notice_batch`, run more completions than `retained_finished` to
  trigger eviction pressure, assert pinned IDs remain in the map and resolve via
  `bash_output` until `complete_notice_batch` unpins them, then verify normal
  unpinned retention resumes.
- `Inner::drop`: create manager/child contexts, spawn long-running job with
  grandchild, drop root and child contexts/handles without calling async drain;
  assert within bound that PGIDs are dead (Drop cancels token and SIGKILLs).
- External runner:
  - receives exact `pluto.external-runner/v1` JSON on stdin for a background
    call;
  - runner that never reads stdin with a 1 MiB command payload fails handshake
    within `command_timeout` and group is killed;
  - `bash_kill` issued while runner blocks on stdin interrupts the handshake
    immediately, well before `command_timeout`.
- Pipe-holding descendant: shell exits while a child keeps stdout open; job
  reaches terminal status within ~500 ms + scheduling bound, readers are aborted,
  and remaining group members are killed.
- macOS Seatbelt background confinement (`#[cfg(target_os = "macos")]`, gated by
  `require_seatbelt`): background command writes a file inside workspace
  (control MUST succeed) and tries to write an outside sentinel (MUST fail and
  sentinel absent). Do not claim bubblewrap coverage without running it.

### Runner tests (`agent/runner/tests.rs` or focused module) with scripted provider

- Background `bash` call via real `AgentRunner` returns `bg_` ID in persisted
  `Role::Tool` result and reaches `Idle` without waiting for process exit.
- Completion while `Idle`: observer sends `Progress`; provider request count
  stays unchanged while idle (no auto-wake); FSM stays `Idle`. Next user prompt
  includes exactly one fixed `Role::System` notice (contains `bg_` ID/status, no
  command preview) and subsequent request does not repeat it.
- Completion mid-turn (job exits while sibling foreground tool runs): notice is
  persisted before next `spawn_llm_task` and appears once in that model request;
  provider request messages have valid tool-call/`Role::Tool` adjacency around
  every `Role::System` notice.
- `CancelRequested` during a later foreground `sleep` kills the foreground
  process group but leaves background job running and still readable/killable
  by a later prompt.
- `save_messages` failure path: add a `#[cfg(test)]` fail-once hook on the store
  (do not close the SQLite pool). Assert turn still starts/completes model
  request, `notice_pending` flags remain set, warning is logged, and next notice
  boundary delivers the notice once without duplicates.
- Barrier-synchronized `close_admission` racing concurrent `manager.spawn` calls:
  every admitted job is tracked and killed by shutdown drain; every rejected
  call returns `AdmissionClosed` with zero surviving spawned processes.
- Root actor early `Err` return and task abort trigger run-loop RAII guard
  `close_admission` and kill background PGIDs. `AgentRunner::shutdown()` signal
  followed by **joining the actor handle** kills background jobs. Child
  (`one_run`) runner shutdown / child context drop alone does not kill shared
  manager jobs.
- Child-context tests: job spawned via `.child(subagent_id)` records `owner` as
  that subagent and survives `.child()` context drop and subagent context
  `mutations().settle()`.

### TUI, ACP, mock-headless, and tmux tests

- Reducer-level tests through `UiState::reduce(UiEvent::App(PlutoEvent::Agent(
  AgentEvent::Progress(...))))`:
  1. Idle `Progress`: composer available, not busy, notice cemented once.
  2. Live `Markdown` in an open code fence / mid-table: `Progress` does not cement
     partial Markdown or split the document; full Markdown renders once.
  3. Compact mode unresolved `•` activity rail: `Progress` does not cement an
     `ActivityReceipt`; later `ToolResult` resolves rows and each tool result
     renders once. Add a named seed in `pluto-cli/src/ui/regression_seeds.rs` for
     the frozen-rail regression.
- `toolview` unit tests: KnownTool parse/`Into<&str>` round-trip, cross-registry
  test passes, non-grouping labels, `task_id` target and `"background jobs"`
  default, background `bash` badge. Review any affected `.snap` with
  `cargo insta review`.
- `approval.rs` tests: `run_in_background` literal `true` produces warning row in
  `render_approval`; `false`, missing, string `"true"`, number `1` do not.
- `ShutdownReport` tests: `background` field participates in `all_clean()`;
  background process groups are killed even when the actor task is force-aborted
  at `SHUTDOWN_JOIN_TIMEOUT`.
- ACP tests:
  - Idle `Progress` then next prompt `TextChunk` have different message IDs and
    notice never reuses `assistant_message_id`;
  - `Progress` between model text chunks uses a fresh ID and model `TextChunk`
    IDs and exact text are unchanged (no `[pluto]` injected into model text);
  - permission request raw args include `run_in_background: true`;
  - `Session::shutdown` kills background PGIDs and does not deadlock with a
    blocked `bash_output` or `bash_kill`.
- Mock-LLM headless E2E in `pluto-cli/tests/mock_headless.rs` (real HTTP, SSE,
  tool registry, sandbox, actor; hermetic workspace and `HOME`):
  - `run_in_background` when sandbox is unavailable requests host approval;
    denial (and `--no-sandbox` host path) starts no process and creates no marker
    file (control: approved equivalent creates marker).
  - Approved background command starts; model polls with `bash_output` and kills
    with `bash_kill` or finishes turn; assert all job process groups are dead
    before `Headless::run` returns.
  - Assert completed headless background run emits no `progress` schema outside
    v5 and exits without hanging on late `Progress`.
- One focused real-terminal test appended to existing
  `pluto-cli/tests/tmux_interrupts.rs` (do NOT create a new `tests/*.rs` file, so
  `xtask`'s `CLI_TERMINAL_TESTS` list needs no edit): start background shell +
  grandchild with heartbeat marker files, let prompt finish, press `Esc` during
  a subsequent slow prompt and verify background keeps running and composer
  becomes usable after cancellation, then quit Pluto and verify both processes
  stop side effects and exit. Justification: spans real Esc key translation,
  cancel state machine, and quit-time process-group cleanup across boundaries.

### Mutation checks (required by root `AGENTS.md`)

Reintroduce each defect, run the guarding test and confirm it fails, then restore:

1. Move `tracker.spawn` after releasing the manager mutex → barrier race test
   fails or detects untracked/unclosed task.
2. Remove `JobExitGuard` terminal/slot cleanup → aborted-worker slot-leak test
   fails (`max_running = 1` blocks second spawn).
3. Compute `next_offset` from `from_utf8_lossy` string length or skip baseline
   `borrow_and_update` → UTF-8 cursor or no-missed-wakeup test fails.
4. Revert `Screen::on_progress` to `settle_live_region()` → unresolved-rail and
   mid-fence reducer tests fail. Revert ACP `Progress` to `send_notice` → ACP ID
   tests fail.
5. Move handshake kill handling after `stdin.write_all` → blocked-runner kill
   test times out on its outer assertion and fails.
6. Self-chosen mutation from the new code (not from the known-bug list above),
   e.g. `>=` vs `>` in `max_running` admission or `>` vs `>=` in `has_more`, and
   verify a test catches it.

### Required gates before merge

Per-crate runs are for iteration only; workspace build is mandatory per root
`AGENTS.md` feature-unification rules:

- `cargo test -p pluto-engine`
- `cargo test -p pluto-acp`
- `cargo test --workspace`
- `cargo fmt --check`
- `cargo test -p pluto-cli`
- `cargo test -p pluto-cli --test mock_headless`
- `PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants`
- `cargo check -p pluto-cli --all-targets --features bench`
- `cargo clippy -p pluto-cli --all-targets --features bench -- -D warnings`
- `cargo clippy -p pluto-engine --all-targets -- -D warnings`
- `cargo test -p pluto-cli --test tmux_interrupts -- --nocapture`

tmux may skip locally only with a clear missing-tmux message and is a hard
failure under `CI`. Do not weaken that gate. Record honestly which gates ran and
any that were skipped.
