# Background process view above the composer


## Status

Approved by read-only review subagent (three review rounds, final verdict
`VERDICT: APPROVE`) and implemented on branch `bg_shell`. Moved to
`docs/plans/done/` per `AGENTS.md`. Authoritative user and architecture notes are
in `docs/TOOLS.md` (`TUI background process view`) and `docs/ARCHITECTURE.md`
(background shell jobs subsection).

Implementation notes relative to review:

- `BackgroundJobsState.detail` is stored as `Option<Box<BackgroundJobDetail>>`
  so `Modal::Overlay(OverlayState)` passes clippy's `large_enum_variant` check
  without a lint allow.
- `/bg` (`pluto.session.background_jobs`) sits immediately after `/context` in
  the session palette group, keeping `/context` as the first available row on a
  busy root palette. Six palette snapshot goldens were reviewed and updated
  solely for the added `bg` row (and one fuzzy near-miss line naming `bg`).
- All five planned mutation checks were run and caught by named tests with
  byte-identical file restoration.
- Post-implementation subagent code review also fixed: benchmark enters Detail
  via real `Enter` and asserts Detail render; empty Output box no longer pushes
  an unbudgeted interior row and `shown` counts only pushed rows; `Progress`
  refresh triggers only on background command completion prefix; doc wording
  states `try_send` drops on full channel rather than coalescing.

## Goal

Give Pluto an interactive, Claude Code–style background shell process view in
the TUI: a compact volatile indicator docked above the composer whenever
background jobs are active, plus an interactive `/bg` modal view with a job
list and a per-job detail screen showing status, runtime, full command, and a
live last-10-lines output box with stop/back/close keys.

Non-goals:

- No changes to background job lifecycle, approval policy, `ToolFilter`,
  `bash_output`/`bash_kill` JSON wire contracts, or process-group signal rules.
- No daemonization, cross-process reattach, or persistence of background jobs.
- No new `Region` variant, `LayoutFeedback` field, `AgentEvent` variant, or
  `OverlayAction` variant.

## Target behavior (row sequence, no box-art diagram in this doc)

Detail view for one job renders above the composer as modal overlay content:

1. Plain command heading (bounded first meaningful segment of command) and a
   subtitle line `shell` (plus ` · {owner}` when owner is not `root`).
2. `Status:   {running|cancelling|exited|killed|timed_out|failed}`.
3. `Runtime:  {duration}` formatted compactly (`32m 4s` or `45s`), computed at
   render from `started_at` and `ended_at.unwrap_or_else(Instant::now)` so it is
   frozen once terminal.
4. `Command:` label followed by soft-wrapped full command text (clipped with a
   `…` marker only when row budget forces it, or `… (truncated)` when the 8 KiB
   stored command cap was hit).
5. Blank line, `Output` label, and a Unicode rounded box drawn with row strings
   using `╭`/`─`/`╮`, `│` body rows, `╰`/`─`/`╯`.
6. Inside the box: up to 10 live tail lines, each formatted as
   `{elapsed_secs:>5}s  {line_text}` (bounded, control-stripped plain text,
   never containing ESC/control characters), chronological order top to bottom.
7. Box close border, then muted `Showing {shown} lines` plus trailing muted
   ` · more above` when `detail.has_more_lines` is true.
8. Footer key hints (exact strings, may wrap or truncate cleanly on tiny widths):
   - Detail: `← to go back · x to stop · enter/space to close · esc to close`
   - List: `↑/↓ to choose · enter to open · x to stop · esc to close`

Row budget rules (MUST hold for all terminal widths/heights):

- `BackgroundJobsView::render_limited(ctx, state, rows)` NEVER pushes more than
  `rows` lines into `ctx`.
- When rows are tight, shrink output box body lines first (10 down to as few as
  fit, updating `Showing {shown} lines` to match actual shown count; omit box
  entirely if budget cannot fit border+label), then clip wrapped command rows
  with a `…` line, keeping status/footer as space permits. Never exceed `rows`.
- Rows never exceed terminal display width and never reach wrap-pending final
  column (use `pluto_tui` width/truncate helpers with `width.max(1)` pattern).
- Detail mode shows a fixed tail window and keyboard selection only (no mouse
  scroll state), so `LayoutFeedback` and `child_session_body` stay unchanged.

## 1. Engine additions (`pluto-engine/src/tools/background.rs`, `tools/mod.rs`)

Re-export all new `pub` types in `pluto-engine/src/tools/mod.rs` alongside the
existing `pub use background::{...}` line so `pluto-cli` can import them.

### Retained command and bounded line buffer

- Constants:
  - `MAX_COMMAND_STORE_BYTES = 8 * 1024`
  - `MAX_LINE_BUFFER_LINES = 200`
  - `MAX_LINE_TEXT_BYTES = 512`
  - `MAX_PARTIAL_LINE_BYTES = 1024`
  - `pub const BACKGROUND_DETAIL_OUTPUT_LINES: usize = 10;`
- `clean_command_text(raw: &str, max_bytes: usize) -> (String, bool)` returns
  `(text, truncated)`. Replaces `\r` and `\t` with single spaces, preserves
  `\n`, strips all other control characters (including ESC and DEL), and stops
  at the last UTF-8 char boundary fitting `max_bytes` (`truncated = true` iff
  input had remaining non-dropped chars that did not fit).
- `JobShared` gains `full_command: String` and `command_truncated: bool` set once
  in `spawn` via `clean_command_text(&req.command_label, MAX_COMMAND_STORE_BYTES)`.
  `command_preview` (120 bytes) is unchanged for tool JSON and compact lists.
- `JobState` gains `lines: LineTail` containing:
  - `completed: VecDeque<BackgroundOutputLine>` (cap 200; `BackgroundOutputLine`
    has `pub elapsed_secs: u64, pub text: String`)
  - `partial_stdout: Vec<u8>` and `partial_stderr: Vec<u8>`, each retaining at
    most the last 1024 raw bytes of an unterminated line
  - `partial_stdout_elapsed_secs: u64` and `partial_stderr_elapsed_secs: u64`:
    set to the current `elapsed_secs` ONLY when that stream's partial buffer
    was EMPTY before the push (first byte of that unterminated line) and reset
    on newline flush. Snapshots use this stored start-of-line timestamp, never
    snapshot wall time, so two snapshots with unchanged bytes compare equal
    across any time gap (`PartialEq` stability).
  - `dropped_completed: u64` counting lines evicted from the 200-line buffer.
- `read_into_ring` feeds `st.lines.push_bytes(&chunk[..n], is_stderr, elapsed_secs)`
  inside the SAME `job.lock_state()` critical section that feeds `st.stdout` or
  `st.stderr` (`elapsed_secs = job.started_at.elapsed().as_secs()` computed before
  taking `st` lock). No extra lock and no lock-order change.
- `LineTail::push_bytes(chunk, is_stderr, elapsed_secs)` MUST split the incoming
  chunk on `b'\n'` FIRST and cap ONLY the trailing unterminated remainder —
  never append the whole chunk into a 1024-byte buffer first (that would drop
  complete lines from chunks >1024 bytes):
  - Iterate newline-delimited segments in the chunk by byte indices (no heap
    split allocation). For each segment before a `\n`:
    - Append segment bytes to that stream's `partial_*` buffer (only if segment
      non-empty: if `partial_*` was empty beforehand, record
      `partial_*_elapsed_secs = elapsed_secs` for this line's start; if combined
      length exceeds 1024 bytes, truncate from the front so only the last 1024
      raw bytes of `old_partial + segment` are kept, with transient allocation
      bounded by `old_partial.len() + segment.len()` <= ~17 KiB for a 16 KiB read).
    - Flush that completed line immediately: convert `partial_*` bytes after
      their last `b'\r'` via `String::from_utf8_lossy` ONCE (so multi-byte UTF-8
      split across read chunks or segments decodes cleanly at completion), clean
      text by converting `\t` to space and dropping other control characters
      (ESC, BEL, NUL, DEL), cap at 512 bytes on a UTF-8 char boundary, push
      `BackgroundOutputLine { elapsed_secs: line_start_secs, text }` (where
      `line_start_secs` is the partial's recorded `partial_*_elapsed_secs` when
      partial was non-empty or the line's first-byte timestamp) into `completed`,
      pop front and increment `dropped_completed` if `completed.len() > 200`,
      and clear `partial_*` to empty (so next segment starts a fresh line).
  - After the loop, if a non-empty unterminated remainder `chunk[start..]`
    remains: if `partial_*` is currently empty set `partial_*_elapsed_secs = elapsed_secs`
    (this correctly sets the timestamp for `"a\nbc"` remainder `"bc"` to
    `elapsed_secs`, never 0), then append remainder bytes to `partial_*` keeping
    at most the last 1024 bytes. Never append completed text back into `partial_*`.

### Public DTOs and manager methods

Add `pub` types deriving `Debug, Clone, PartialEq, Eq` (all re-exported):

- `BackgroundJobSummary`:
  - `pub task_id: String`
  - `pub status: BackgroundTaskStatus`
  - `pub owner: String`
  - `pub command_preview: String`
  - `pub started_at: std::time::Instant`
  - `pub ended_at: Option<std::time::Instant>`
  - `pub exit_code: Option<i32>`
  - `pub signal: Option<i32>`
  - `pub is_active: bool` (`Running` or `Cancelling`)
- `BackgroundOutputLine` (`pub elapsed_secs: u64`, `pub text: String`)
- `BackgroundJobDetail`:
  - `pub summary: BackgroundJobSummary`
  - `pub command: String`
  - `pub command_truncated: bool`
  - `pub lines: Vec<BackgroundOutputLine>` (at most requested `max_lines`)
  - `pub has_more_lines: bool` (`dropped_completed > 0` OR total combined
    completed+partial candidate lines exceeded `max_lines`)
  - `pub detail: Option<String>` (failure detail sanitized via control strip)
- `BackgroundUiSnapshot`:
  - `pub jobs: Vec<BackgroundJobSummary>`
  - `pub detail: Option<BackgroundJobDetail>`

`pub fn ui_snapshot(&self, detail_for: Option<&BackgroundTaskId>, max_lines: usize) -> BackgroundUiSnapshot`:

- Read-only with respect to notices and eviction: MUST NOT call `self.get_job`
  (re-locks `map` -> deadlock), `clear_notice_for`, `evict_terminal_locked`, or
  read-modify `notice_pending`/`notice_pinned`. Viewing jobs in UI never consumes
  or suppresses model completion notices.
- Holds `map` lock (`self.inner.lock_map()`), locks each job's `state` in a scoped
  block and drops guard before next job (`map -> state` order only).
- `jobs` contains all retained jobs sorted: active (`is_active`) first, then
  `spawn_seq` descending (newest first) within active and terminal groups.
- `detail` populated from `map.jobs.get(id)` only if `detail_for` matches a
  present job. Tail candidates are `completed` followed by non-empty
  `partial_stdout` then non-empty `partial_stderr` (partial entries built using
  their stored `partial_*_elapsed_secs` and snapshot-time line text cleanup);
  take last `max_lines` preserving chronological order.

`pub fn request_kill_for_ui(&self, raw_task_id: &str, force: bool) -> bool`:

- Parse `BackgroundTaskId::try_from(raw_task_id)`; malformed -> `false` (no panic,
  no signal).
- Under `map` lock find and clone `Arc<JobShared>`; drop `map` lock.
- If job already terminal, return `true` idempotently (send nothing).
- Otherwise `job.kill_tx.send_replace(Some(if force { KillMode::Force } else { KillMode::Graceful }))`
  and return `true`. `watch::Sender::send_replace` is synchronous and does not
  panic if receiver dropped.
- NEVER call `job.group` signal methods from UI thread: worker/`GroupController`
  remains sole signal owner so SIGKILL fires at most once and child reaping and
  `record_terminal` always run. Killing via UI produces the normal terminal
  `Progress` event (when admission open) and normal pending model notice like
  any other kill—view refresh does not itself touch `notice_pending`.

## 2. TUI state, modal stack, commands, effects

Architecture follows `/permissions` and `/resume`: reducer and `render` never
touch `BackgroundCommandManager` or spawn tasks; effect executors never mutate
`Screen` directly and deliver results back as `UiCommand` via the existing
`control` channel (`effects.rs:41-55`, `deliver`).

### State and overlay (`ui/background_jobs.rs`, `ui/overlay.rs`, `ui/modal.rs`)

- New module `pluto-cli/src/ui/background_jobs.rs` (registered in `ui/mod.rs`):
  - `#[derive(Debug, Clone, PartialEq, Eq)] pub(crate) enum BackgroundJobsMode { List, Detail }`
  - `#[derive(Debug, Clone, PartialEq, Eq)] pub(crate) struct BackgroundJobsState`
    (all four derives REQUIRED by `OverlayState`'s `#[derive(Debug, Clone, PartialEq, Eq)]`).
    Fields:
    - `mode: BackgroundJobsMode`
    - `detail_task_id: Option<String>` (`Some` iff `mode == Detail`)
    - `jobs: Vec<BackgroundJobSummary>`
    - `detail: Option<BackgroundJobDetail>`
    - `selected_task_id: Option<String>`
    - `notice: Option<String>` (muted inline notice)
  - `apply_snapshot(&mut self, snapshot: BackgroundUiSnapshot)`:
    - Updates `jobs`; updates `detail` only when `mode == Detail` and
      `snapshot.detail` belongs to `detail_task_id` (if `snapshot.detail` is
      `None` while its ID is still in `jobs` keep prior `detail` only if it
      matches `detail_task_id`; otherwise clear stale `detail`).
    - Preserves highlight by `selected_task_id` identity if still in `jobs`
      (recompute index on selection moves/render from `selected_task_id`; never
      keep a bare index that drifts on reorder). Default highlight first job.
    - In `Detail` mode if `detail_task_id` is absent from `jobs` (evicted or
      unknown): switch to `List` mode, clear `detail_task_id` and `detail`, and
      set `notice` to a bounded plain string noting that task is no longer retained.
  - `handle_key(&mut self, key: Key) -> OverlayAction` (exhaustive match on `Key`
    with no wildcard swallowing new key variants—use explicit group arms like
    `filtered_list_key` in `overlay.rs:75`):
    - List mode:
      - `Key::Esc` -> `OverlayAction::Close`
      - `Key::Up` / `Key::Down` -> move selection among `jobs` -> `Noop`
      - `Key::Enter` -> if a selected job exists, switch `mode = Detail`,
        `detail_task_id = Some(id)`, and return
        `OverlayAction::Emit(UiEffect::RefreshBackgroundJobs { detail_task_id: Some(id) })`;
        else `Noop`
      - `Key::Char('x')` -> if selected non-active job? Allow stop on active jobs
        (`is_active`); emit `OverlayAction::Emit(UiEffect::StopBackgroundJob { task_id, force: false, detail_task_id: None })`
        on active selected job, else `Noop`
      - `Key::Char('X')` -> same with `force: true`
      - All other keys -> `Noop` (swallowed by modal so `x`/letters NEVER reach composer)
    - Detail mode:
      - `Key::Left` -> switch `mode = List`, `detail_task_id = None` (keep
        `selected_task_id` on this job), return
        `OverlayAction::Emit(UiEffect::RefreshBackgroundJobs { detail_task_id: None })`
      - `Key::Esc` | `Key::Enter` | `Key::Char(' ')` -> `OverlayAction::Close`
      - `Key::Char('x')` -> `OverlayAction::Emit(UiEffect::StopBackgroundJob { task_id, force: false, detail_task_id: self.detail_task_id.clone() })` (when job nonterminal, else `Noop`)
      - `Key::Char('X')` -> same with `force: true`
      - All other keys -> `Noop`

- `ui/overlay.rs`:
  - Add `OverlayState::BackgroundJobs(BackgroundJobsState)` doc-commented `/bg`.
  - Add to `overlay_accessors!` invocation (`background_jobs_ref`, `background_jobs_mut`)
    and constructor `pub fn background_jobs(state: BackgroundJobsState) -> Self`.
  - Add exhaustive `Self::BackgroundJobs(state) => state.handle_key(key)` arm in
    `OverlayState::handle_key` (no `_` arm).
  - NO `OverlayAction` enum changes (`OverlayAction::Emit` already handles both
    refresh and stop effects: `Screen::handle_overlay_key` at `modal.rs:458`
    calls `handle_overlay_effect` -> `prepare_overlay_effect`, whose default
    path returns `Some(effect)`).

- `Screen` and `ModalStack` behavior (`ui/screen/modal.rs`, `ui/modal.rs`, `ui/screen/session.rs`):
  - `ModalStack` (`ui/modal.rs:36-113`) orders `Approval` strictly above `Overlay`
    (`Priority`), holds at most ONE modal per class, `set_overlay` replaces the
    overlay slot, `close_overlay()` removes only `Priority::Overlay`.
    `OverlayAction::Close` calls `self.modals.close_overlay()` (`modal.rs:450`),
    which closes the overlay ONLY and never cancels a turn. `Esc` reaches overlay
    handling before turn cancel (`state.rs:502` vs `state.rs:568`), and space is
    `Key::Char(' ')` (`ui/input.rs:19`).
  - `Screen::open_background_jobs(&mut self, snapshot: BackgroundUiSnapshot)`:
    - Calls `self.composer.close_palette()` and `self.composer.clear_command_error()` ONLY.
    - NEVER calls `composer.clear()` or mutates composer text (async command may
      land after user typed more; do not copy `open_permissions_picker`'s
      `composer.clear()`).
    - Calls `self.modals.set_overlay(OverlayState::background_jobs(...))` with
      `mode = List`, cached docked state updated too. Because `Approval` has
      higher priority it stays on top even if present; overlay sits underneath.
  - `Screen::update_background_jobs_snapshot(&mut self, snapshot: BackgroundUiSnapshot)`:
    - Updates docked bar cache always. Updates an ALREADY-OPEN `BackgroundJobs`
      overlay via `self.modals.overlay_mut()` (if `Some(OverlayState::BackgroundJobs(st))`)
      and NEVER calls `set_overlay` here, so a late snapshot after `Esc` can
      never reopen a closed modal.
  - `Screen::session_id(&self) -> &str` getter added in `ui/screen/session.rs`
    returning `&self.session_id` (field private).
  - Session reset: do NOT hook `start_session` (`session.rs:138` early-returns
    after header if header exists). On `/new` or `/resume` `ExecutionOutcome::LaunchSession`
    breaks out of `run_event_loop` (`event_loop.rs:495-498`) and outer loop builds
    a fresh `UiState`, `Screen`, `runner`, and `EffectDeps` (`effects.rs` built per
    session) with a fresh session channel—so old session jobs/overlays and old
    in-flight effect channels are gone. `session_id` tagging on `UiCommand` adds
    belt-and-braces protection against same-channel stale delivery. In unit tests
    without a header, set session id via `state.screen_mut().start_session("session-a")`
    (note in tests if header already cemented `session_id` differs, initialize
    `session-a` once at test setup).

### Cached docked state on `Screen`

- Store `background_active_count: usize` (derived from `snapshot.jobs` count of
  `is_active == true`) and `background_jobs_known: bool` on `Screen` (default 0 /
  false; updated by both open and update snapshot helpers). Renderer reads these
  two plain fields only—no manager locks or allocations in render.

### `UiEffect` and `UiCommand` (`ui/contract.rs`, `ui/state.rs`, `runtime/effects.rs`)

New `UiEffect` variants (alongside `OpenPermissionsPicker` in `ui/contract.rs`):

- `OpenBackgroundJobs`
- `RefreshBackgroundJobs { detail_task_id: Option<String> }`
- `StopBackgroundJob { task_id: String, force: bool, detail_task_id: Option<String> }`

New `UiCommand` variant (alongside `UiCommand::PermissionsPicker` in `ui/contract.rs:165`):

- `BackgroundJobsSnapshot { session_id: String, snapshot: BackgroundUiSnapshot, open: bool }`

Reducer handling in the `UiCommand` match (`state.rs:729` area):

- `BackgroundJobsSnapshot { session_id, snapshot, open }`:
  - If `session_id != self.model.session_id()` -> return `Vec::new()` immediately
    (ignore stale snapshot entirely: neither dock cache nor overlay touched).
  - If `open == true`: call `self.model.open_background_jobs(snapshot)` -> returns
    `Vec::new()` (no prompt submitted, composer untouched, Approval modal above
    stays front).
  - If `open == false`: call `self.model.update_background_jobs_snapshot(snapshot)`
    -> returns `Vec::new()`.

Refresh effects emitted by reducer events (non-tick):

- `AgentEvent::ToolResult` for `name == "bash"` and `status == ToolStatus::Ok` with
  `output.contains("\"mode\":\"background\"")` -> append
  `UiEffect::RefreshBackgroundJobs { detail_task_id: None }` to returned effects.
- `AgentEvent::Progress` -> append `UiEffect::RefreshBackgroundJobs { detail_task_id: None }`
  (for open list or docked bar update; detail view's next 250 ms tick gets detail).

Tick refresh (`runtime/event_loop.rs` + `UiState`):

- Leave `UiEvent::Tick` reducer and `reduce_without_effects` untouched
  (`reduce_without_effects` at `event_loop.rs:1258` debug-asserts no effects).
- Add `pub(crate) fn background_tick_refresh_effects(&mut self) -> Vec<UiEffect>`
  on `UiState` (mutates `self.last_background_refresh: Option<Instant>` directly,
  does NOT call `self.reduce`).
- In `reduce_ui_message`'s `UiMessage::Tick` arm (`event_loop.rs:1309-1313`), keep
  `let needs_draw = state.tick_needs_draw(); reduce_without_effects(state, UiEvent::Tick);`
  and return `(state.background_tick_refresh_effects(), PromptDispatch::SubmitToRunner, needs_draw)`
  instead of `Vec::new()`. `handle_ui_message` (`event_loop.rs:1231-1234`) already
  passes returned effects into `execute_effects`.
- `background_tick_refresh_effects` returns `Vec::new()` when
  `BackgroundJobs` overlay is NOT open. While open: at most once per 250 ms returns
  `vec![UiEffect::RefreshBackgroundJobs { detail_task_id }]` (`Some(id)` in Detail,
  `None` in List); otherwise `Vec::new()`. Throttle also guards `Instant::now()`.

`UiState::tick_needs_draw` (`ui/state.rs:289`):

- Add `|| self.model.background_detail_active()` where `background_detail_active()`
  on `Screen` is true only when an open `OverlayState::BackgroundJobs` is in
  `Detail` mode and its current detail summary `is_active` is true. Updates
  `Runtime` display while watching a live job (mirrors `has_live_subagent()`).

`runtime/effects.rs` `EffectDeps::execute` arms (uses per-session `self.runner`,
`self.session_id`, `self.control`—all fixed per session lifetime):

- `UiEffect::OpenBackgroundJobs`:
  - Mirror `spawn_grant_listing` (`effects.rs:518-539`): clone `runner`, `control`,
    `session_id`, `self.spawn("background_jobs_open", async move { ... })`.
  - Inside task read `manager = runner.execution_context().background_commands()`,
    `snapshot = manager.ui_snapshot(None, BACKGROUND_DETAIL_OUTPUT_LINES)`, then
    `deliver(&control, UiCommand::BackgroundJobsSnapshot { session_id, snapshot, open: true }, "background jobs open").await`
    (explicit user open never dropped on full channel).
- `UiEffect::RefreshBackgroundJobs { detail_task_id }`:
  - Parse `detail_task_id` to `BackgroundTaskId` (`None` on error), read snapshot
    synchronously from `self.runner.execution_context().background_commands()`.
  - Send via `self.control.try_send(UiCommand::BackgroundJobsSnapshot { session_id: self.session_id.clone(), snapshot, open: false })`:
    - `Ok(())` fine; `Full(_)` -> `tracing::debug!` and drop (full-state snapshot
      so next refresh supersedes—never await on full channel for a poll).
    - `Closed(_)` -> `tracing::debug!` and continue shutdown.
  - Execute inline in `EffectDeps::execute` (synchronous work is microseconds
    under bounded locks; no `self.spawn` needed for these polls). Check `execute`
    is an `async fn` where a brief sync block is fine (same as `request_kill_for_ui`).
- `UiEffect::StopBackgroundJob { task_id, force, detail_task_id }`:
  - Parse `detail_task_id` for `ui_snapshot`; call
    `manager.request_kill_for_ui(&task_id, force)` first, then immediately read
    fresh `ui_snapshot` and send via `control.try_send(..., open: false)` with
    same Full/Closed handling so status refreshes immediately even while `cancelling`.
- Audit ALL exhaustive `match` statements on `UiEffect` across `pluto-cli`
  (compiler-guided; also grep `match effect` / `match ui_effect` in `renderer.rs`,
  `event_loop.rs`, mock driver) to ensure new variants are explicitly handled
  where an exhaustive arm or catch-all would otherwise silently swallow them.
  Specifically check mock/runtime driver effect loop and `ui/command` effect
  validators if present.

### Slash command (`ui/command.rs`, `builtins.rs`, `dispatch.rs`)

- Const `BACKGROUND_JOBS_COMMAND: &str = "pluto.session.background_jobs"` in
  `ui/command.rs`.
- Register in `builtins.rs` as
  `session(command(BACKGROUND_JOBS_COMMAND, &["bg"], "list and inspect background shell jobs", ArgumentSchema::None)?)`
  (same pattern as `CONTEXT_COMMAND`, no special `PaletteAffordance` flag).
- Handle `BACKGROUND_JOBS_COMMAND` in `ui/command/dispatch.rs` (mirror
  `PERMISSIONS_COMMAND` around `dispatch.rs:306`) returning
  `vec![UiEffect::OpenBackgroundJobs]`. Verify palette selection path goes
  through same dispatch or also map palette entry to `OpenBackgroundJobs` if
  palette uses separate arm (check tests asserting builtin list/counts and update
  them honestly).

### View components (`ui/components/background_jobs.rs`, `view/layout.rs`)

- `pub(crate) struct BackgroundJobsView` with
  `pub(crate) fn render_limited(ctx: &mut ViewContext, state: &BackgroundJobsState, rows: usize)`
  and `pub(crate) struct BackgroundJobsBar` with
  `pub(crate) fn render_into_band(ctx: &mut ViewContext, active_count: usize, budget_rows: usize) -> bool`.
- Push overlay rows to `Region::Palette` (exact region used by
  `components/child_session.rs:138` and `components/subagent_picker.rs:36`), so
  overlays never cement to scrollback (`repaint_invariants` property 5 holds).
- Defensive render-time sanitizer strips `ch.is_control()` on every string
  fragment formatted into `Span`s in addition to engine-side sanitization.
- Width discipline: cap every emitted `Row` via `pluto_tui` width/truncate helpers
  so `row_width <= ctx.width` and never ends at wrap-pending final column; handle
  `ctx.width == 0` (push nothing) and `ctx.width == 1` without panics.
- In `view/layout.rs::render_overlay` (`layout.rs:428`) add exhaustive arm
  `OverlayState::BackgroundJobs(state) => { BackgroundJobsView::render_limited(ctx, state, rows); None }`
  (returns `None` for `Option<ChildSessionBody>`).
- Docked bar in `compose_live_tail` (`layout.rs:215–375`):
  - Render `BackgroundJobsBar` row into `band` BEFORE calling
    `StateBandView::render_limited`, with `bar_wants_row = band_can_render && active_background_count > 0`
    (`band_can_render` is `!front_is_overlay && !palette_visible`; `front_is_overlay`
    is true for both overlay and approval modals, so bar is hidden behind all
    front modals and palette).
  - Track `bar_rendered: bool`. Call `StateBandView::render_limited` with remaining
    budget inside `band`; if BOTH bar and state band rendered, insert one plain
    separator row between them inside `band` when budget allows.
  - Compute `let band_or_bar_rendered = band_rendered || bar_rendered;` and change
    `if band_rendered {` to `if band_or_bar_rendered {` so `band.lines` (including
    the bar) are always appended in that branch and appended with existing gap
    and `append_tail` before `trim_activity_live_to_fit`/layout feedback. When
    `bar_rendered` is false the existing `band_rendered` branches are unchanged;
    when `bar_rendered` is true `band_or_bar_rendered` is true so the fallback
    path never drops bar lines. Bar rows are inside `band`, which is already
    bounded by `band_budget = term_height - occupied_live - band_gap_rows`, so
    composer and live rows cannot be pushed off screen.
  - Bar text is static: `• {active_count} background job{s} active · /bg to view`
    (exact pluralization pinned in tests: `1 background job active`, `2 background jobs active`).
    Static marker `•` (no animated frames) so Idle TUI does not redraw for spinner ticks.

## 3. Repo gate hygiene (`xtask`, AGENTS, profiler gate)

- In `xtask/src/main.rs`:
  - `CLI_TERMINAL_TESTS` array length 5 -> 6, add `"tmux_background"` (satisfies
    `check_cli_test_coverage` at `xtask/src/main.rs:492` and documents that `FAST`
    skips real terminal targets; `FULL` runs `cargo test --locked -p pluto-cli`
    via `"cli all tests"` which runs it).
  - Add `"background_headless"` to `FAST` `"cli process tests"` `--test` list
    (`xtask/src/main.rs:88-108`).
- Update `pluto-cli/AGENTS.md` around lines 73–76: list all SIX files matching
  `CLI_TERMINAL_TESTS` (`tmux_interrupts.rs`, `tmux_resize_reflow.rs`,
  `tmux_task_panel.rs`, `tmux_plan_handoff.rs`, `tmux_terminal_conformance.rs`,
  `tmux_background.rs`) and change "These four" to "These six" so the sentence
  "These six are the only `pluto-cli` integration targets `cargo xtask fast`
  does not run" is literally true (xtask comment at `xtask/src/main.rs:23-32`
  confirms `tmux_terminal_conformance` is also excluded from `FAST`).
- Heavy repaint proptest gate (`pluto-cli/AGENTS.md`):
  `PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants`. Delete any
  `proptest-regressions` files produced by intentional mutation runs.
- Profiler/benchmark gate (`pluto-cli/AGENTS.md` Profiling and benchmark gate):
  - Inspect `pluto-cli/src/ui/profile.rs`, `pluto-cli/src/ui/bench.rs`,
    `pluto-cli/benches/`.
  - Add one production-equivalent benchmark workload rendering a populated
    `BackgroundJobs` detail overlay via the normal view entry point
    (`view::normalize` / `view::layout_live_with_registry` on a pre-seeded
    `Screen` with `OverlayState::BackgroundJobs`—not a test-only render helper).
    Also verify bar adds zero allocations when `active_count == 0` (early return
    before string formatting).
  - Gates: `cargo check -p pluto-cli --all-targets --features bench` and
    `cargo clippy -p pluto-cli --all-targets --features bench -- -D warnings` must
    pass (with documented toolchain-only pre-existing allows noted below).

## 4. Tests and mutation verification

All tests drive real entry points (`BashTool`, manager public APIs, `UiState::reduce`,
production view normalize/render path). No fixed sleeps for synchronization;
use file markers, process signals, condition polling at 40 ms in tmux tests, and
`tokio::time::timeout` bounds.

### Engine unit tests (`tools/background.rs`)

1. `full_command_stored_beyond_preview_cap_and_sanitized`: ~500-byte command with
   ESC and `\t` -> `detail.command.len() > 120`, full tail present, zero control
   chars, `summary.command_preview.len() <= 120`; command >8 KiB sets
   `command_truncated == true` and `command.len() <= 8192`.
2. `line_tail_utf8_cr_and_ansi_cleaning`:
   - Split a multi-byte UTF-8 char across two `push_bytes` calls before `\n` ->
     exact character, no U+FFFD.
   - `"progress 10%\rprogress 99%\n"` -> single line containing `progress 99%`,
     NOT concatenated `10%` text.
   - `"\x1b[2Jclear done\n"` -> `text` has no `\x1b` or control chars.
3. `line_tail_caps_partials_and_snapshot_equality`:
   - 205 lines -> last 10 lines are lines 195..204, `has_more_lines == true`.
   - Partial `"unfinished"` without newline appears once at tail end; then
     `"ed\n"` arrives -> `"unfinisheded"` appears ONCE (no partial duplication).
   - Two snapshots 1.1s apart on a job with an unchanged open partial line compare
     `==` (proves fixed partial `elapsed_secs`); 10,000-byte newline-less line
     leaves partial buffer <=1024 B and returned line <=512 B.

### Engine kill and snapshot tests

4. `ui_snapshot_ordering_readonly_notices_and_detail_filter`:
   - Two jobs (one long `sleep`, one quick `printf`). Snapshot active first,
     `detail_for` populates only requested ID. Assert `notice_pending` and
     `notice_pinned` flags UNCHANGED by `ui_snapshot` calls and pending notice
     batch still deliverable afterwards.
5. `request_kill_for_ui_validates_and_terminates_via_worker`:
   - Malformed `"bg_bad"` and unknown well-formed ID -> `false`, no panic.
   - Real `sleep 30` -> `request_kill_for_ui(id, false)` returns `true`, job
     reaches `Killed` via worker, PGID dead (bounded ESRCH poll), second call
     returns `true` (`already_terminal` semantics internally) without signal.
   - `trap '' TERM` job with `force: false` escalates to SIGKILL; `force: true`
     on running job kills promptly.

### TUI state/reducer/render tests

In `ui/background_jobs.rs`, `ui/state.rs`, and `view/tests.rs` (or new view test
module using `view::normalize_with_registry`):

1. `/bg` submit via `UiState::reduce` produces `UiEffect::OpenBackgroundJobs`,
   no `SubmitPrompt`, composer cleared normally by submit path; palette `bg`
   path produces `OpenBackgroundJobs`. Reducer on
   `UiCommand::BackgroundJobsSnapshot { open: true, session_id }` (after
   `start_session` sets matching session id) opens `OverlayState::BackgroundJobs`
   in `List` and does NOT clear composer text typed AFTER the command
   (set composer input `"draft"` between open effect and snapshot arrival ->
   composer input remains `"draft"` after snapshot!).
2. List keys: `Down`/`Up` move highlight by task_id; `Enter` switches to Detail
   and returns `RefreshBackgroundJobs { detail_task_id: Some(id) }` effect;
   `Esc` closes overlay (`OverlayAction::Close` path) and does NOT emit
   `CancelAgent` or touch turn busy state.
3. Detail keys: `Left` switches to `List` and emits
   `RefreshBackgroundJobs { detail_task_id: None }` with overlay still open;
   each of `Esc`, `Enter`, `Char(' ')` closes overlay; `Char('x')` emits
   `StopBackgroundJob { force: false, detail_task_id: Some(id) }` for active job;
   `Char('X')` emits `force: true`. Composer input NEVER receives `x` or any key
   while overlay open.
4. Closed-overlay isolation: after `Esc` closes overlay, pressing `x` types `x`
   into composer and emits no `StopBackgroundJob`. Late `BackgroundJobsSnapshot { open: false }`
   updates dock cache but does NOT reopen overlay. Snapshot with wrong
   `session_id` changes neither dock cache nor modal stack.
5. Eviction and selection stability: detail target removed from `jobs` in
   `open: false` snapshot -> state returns to `List` with `notice.is_some()`;
   reordering `jobs` between refreshes keeps `selected_task_id` highlighted row
   on the same `task_id` (rendered highlight index asserted or `selected_task_id`).
6. Approval priority: open `BackgroundJobs` then `set_approval` (or approval first
   then `/bg` snapshot open) -> `modals.top()` remains `Modal::Approval` and
   `BackgroundJobs` is underneath; closing approval reveals overlay without
   corruption (use real `ApprovalState` constructor from existing modal tests).
7. Render & layout tests at widths `1, 32, 80, 170` and heights `6, 12, 24, 40`:
   - `render_limited` output line count `<= rows` for every combination;
     detail fields `Status:`, `Runtime:`, `Command:`, `Output` present at generous
     budget and `Showing {shown} lines` matches rendered body line count.
   - 600-char command wraps within width without overflow; line text with ESC
     produces zero `\x1b` in rendered frame strings.
   - Composer marker present when composer budget allows; repaint invariants hold.
   - Docked bar appears above composer when active count > 0 even with empty plan
     task list and no statusline state band content (`band_or_bar_rendered`
     branch); hidden when 0 active jobs and when overlay/approval/palette front;
     never appears in `transcript().cemented()` or native history.
   - Named regression seed in `ui/regression_seeds.rs` asserting background view
     open, repeated snapshot refreshes, and close never cement live transcript
     content or freeze an unresolved activity rail.

### Mutation checks (serial, byte-identical restore in `finally`)

1. Detail `Key::Left` arm returns `OverlayAction::Close` instead of List -> test #3 fails.
2. Remove `session_id` mismatch check in `BackgroundJobsSnapshot` reducer -> test #4 fails.
3. Remove control-char filter in `LineTail` line cleaning -> engine test #2 fails.
4. Make `bar_wants_row` always false in `layout.rs` -> docked bar render test fails.
5. Remove detail `Key::Char('x')` stop arm -> `x` stop effect test fails.

### Real tmux test (`pluto-cli/tests/tmux_background.rs` existing target)

Add `tmux_background_detail_live_output_and_stop`. Use `require_tmux` (fails in CI
if unavailable) and `capture_until` with predicates polling at 40 ms (no fixed
sleeps for readiness). Use `--yolo` and mock LLM via `IsolatedHome::with_config`
like existing test in that file:

- Scripted mock turns:
  - Turn 1: `bash` tool call `{"command":"i=0; echo $$ > bg-view.pid; while [ ! -f stop-view-job ]; do i=$((i+1)); echo tick-$i; sleep 0.1; done","run_in_background":true,"execution":"host"}`.
  - Turn 2 (after spawn tool result): text `TMUX_BG_VIEW_READY` and EndTurn (composer
    Idle while background job keeps running).
  - Turn 3: text `TMUX_AFTER_CLOSE_OK` and EndTurn.
- Steps and state assertions:
  1. Wait for `TMUX_BG_VIEW_READY`, idle composer `│ ❯`, and docked bar text
     `1 background job active` + `/bg to view` above composer. Verify `job.pid`
     process alive externally (`kill -0`).
  2. Wait for composer editable, send `/bg`, Enter. Wait for list view header and
     footer `enter to open`. Assert composer did not submit a new model prompt
     (mock request count unchanged / no new turn started).
  3. Send `Enter` to open detail. Wait for `Status:` and `Command:` and `tick-` in
     pane. Poll pane until a newer `tick-` number appears (live output advancing).
  4. Press `x` (not typed into composer). Poll pane until `Status:` shows
     `killed` AND external PID in `bg-view.pid` is no longer alive (`kill -0` fails).
     Also assert job stop did not cancel any model turn and process group dead.
  5. Press `Esc` to close view. Assert detail labels/Status view gone from front,
     composer `│ ❯` idle and editable, no `Press Ctrl+C again` exit confirmation,
     no cancelled-turn banner from Esc, and follow-up prompt produces
     `TMUX_AFTER_CLOSE_OK` (mock Turn 3 ran).
  6. Clean quit via Ctrl+C twice, `wait_for_exit` code 0.
- Run live on host with `CI=1 TMPDIR=<workspace>/target/tmp` so skip is impossible;
  also confirm sandboxed run skips cleanly without failing when tmux fork denied.

## 5. Documentation

- `docs/TOOLS.md`: add a short subsection in background jobs docs describing the
  docked bar above composer and `/bg` list/detail view, exact keys (list: `↑`/`↓`,
  `Enter`, `x` graceful, `X` force stop, `Esc`; detail: `←` back to list, `x`
  graceful stop, `X` force stop, `Enter`/`Space`/`Esc` close), 10-line sanitized
  tail with per-line elapsed seconds, note that UI viewing never consumes model
  completion notices and never emits a tool result into model history (stopping
  a job from UI causes the normal engine terminal transition and normal notice
  rules), and update worst-case memory note for `LineTail` (~102 KiB text payload
  per job from 200×512 B lines + 2 KiB partials, ~112 KiB budgeted per job with
  container overhead). Also document `/bg` in any user command reference/palette
  help is via `builtins.rs` description.
- `docs/ARCHITECTURE.md`: in background shell jobs subsection add concise paragraph
  covering `ui_snapshot` (read-only, never touches `notice_pending`, `map -> state`
  lock order), `request_kill_for_ui` (routes via `kill_tx` worker channel only,
  never direct `GroupController` signals), `LineTail` bounded sanitized line
  buffer with fixed partial start timestamps, `UiCommand` snapshot flow tagged by
  `session_id`, `OverlayState::BackgroundJobs` volatile `Region::Palette`
  rendering with `render_limited` row budgets, and pure reducer/render with no
  manager locks.
- Move this plan to `docs/plans/done/BACKGROUND_PROCESS_VIEW.md` with a `## Status`
  block once implementation and gates pass (per `AGENTS.md` plans rule).

## 6. Verification commands

Use `TMPDIR` pointed at workspace `target/tmp` when running sandboxed:

- `cargo test -p pluto-engine --lib tools::background`
- `cargo test -p pluto-engine --lib`
- `cargo test -p pluto-cli --lib`
- `cargo test -p pluto-cli --test background_headless --test mock_headless`
- `PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants`
- `cargo check -p pluto-cli --all-targets --features bench`
- `cargo clippy -p pluto-cli --all-targets --features bench -- -D warnings -A deprecated -A clippy::try_from_instead_of_from_str`
  (plain `-D warnings` also surfaces 3 pre-existing lints on untouched lines from
  Rust 1.101 vs MSRV 1.94: `fetch_update` in `budget.rs`/`identity.rs` and
  `FromStr` in `providers/mod.rs`; keep note accurate if any pre-existing lint
  count differs)
- `cargo clippy -p pluto-engine --lib --tests -- -D warnings -A deprecated -A clippy::try_from_instead_of_from_str`
- `cargo check -p xtask`
- Host: `CI=1 cargo test -p pluto-cli --test tmux_background -- --test-threads=1`
