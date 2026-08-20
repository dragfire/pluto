## Decisions

### Engine vs. CLI
The **engine owns** capture and composition: the change ledger, baseline storage, the baseline-vs-current unified diff, and all typed failures. The **CLI owns** presentation: slash parsing/dispatch, the async fetch via `AgentRunner` (the UI never touches a store), the transcript insertion, and the themed/collapsible rendering that reuses the existing tool-block machinery.

```
                           ┌──────────────── engine ────────────────┐
                           │ ExecutionContext                       │
                           │   change_ledger: Arc<Mutex<HashMap>>   │
                           │   record_change(path, existed, prev)   │
                           │   render(path?) -> Vec<DiffOutcome>    │
                           │ write_file / edit_file hook capture    │
                           └───────────▲────────────────────────────┘
                                       │ AgentRunner::workspace_diff
        ───────────────────────────────┼────────────────────────────────
                                       │
   TUI   ┌─ dispatch(/diff) → UiEffect::Diff ─ spawn ─ runner ─┐
         │                              UiCommand::DiffScanned ←┘
         └── reducer(cement_session_diff) → ToolComplete{name:"diff"} ┐
             toolview: mutation-view (colored diff) ← reused        │
   headless ┌─ pluto run --diff <path> → runner ─ print diff ▸ events ┘
```

### Baseline
Stored **in-memory in the engine's `ExecutionContext`** (already per-session), keyed by canonicalized path. Bounded per path at `MAX_DIFF_INPUT_BYTES` (512 KiB, the same cap the diff tool already applies); files larger than that are tracked as `TooLarge` (path + last digest captured, content not stored). A hard `MAX_TRACKED_PATHS` (1024) guards the map's growth. Pruning: a fresh `ExecutionContext` per session run (`runtime::build` / `build_headless`) drops the whole ledger; `/resume` builds a new context, so the baseline resets to that process's start — correct, because "this session" means this session. [`/clear`](does **not** clear it: it resets the *transcript*, not the workspace's change history.

### Typed errors (`pluto_engine::tools::session_changes::DiffError`)
- `PathGone` — tracked path no longer exists on disk.
- `Binary` — baseline or current bytes are not UTF-8 text.
- `TooLarge` — baseline exceeds the 512 KiB cap.
- `Unreadable` — filesystem read failed for another reason.
- `ChangedOutside` — current digest ≠ `last_digest` (the file moved after the tracked tools last wrote it; a bash/external edit).
- `NotTracked` — `/diff <path>` names a path this session's tools never touched.

Per-path outcomes carry `(relative path, error | FileDiff, operation)`; the CLI renders errors as `✗` tool rows and "no changes" as muted notices rather than an empty view.

### Confinement
Capture reuses the exact `write_file`/`edit_file` resolution — the ledger records only paths that already passed `resolve_write_target`/`resolve_existing` and `revalidate_target`, all of which reject anything outside the workspace root. Baseline content (`previous`/`text`) is the same bounded, in-workspace byte the tool itself read. The `--diff` headless path also goes through the ledger keyed by canonical in-workspace paths.

### Rendering reuse
`/diff` cements one `LiveContent::ToolComplete { name: "diff", … , status: Ok }` per changed path whose report JSON is a `MutationReport` with `operation: "create"|"modify"`. `toolview` gains a small mutation-view branch for the synthetic `diff` name (sharing `diff_rows`/`diff_color`/`mutation_view`), so each block gets the existing colored + numbered + expandable diff body, and engine truncation renders as `(diff truncated)` — no second diff renderer, and no new engine diff LCS (it calls `unified_diff` directly).

## File-by-file change list

**Engine**
1. `pluto-engine/src/tools/session_changes.rs` — new: `Baseline`, `TrackedFile`, `ChangeLedgerHandle`, `DiffError`, `DiffOutcome`, `render_all`/`render_one`; `record_change` writes baseline only on first touch, else refreshes `last_digest`.
2. `context.rs` — add `changes: Arc<Mutex<HashMap<PathBuf, TrackedFile>>>`, `change_ledger` accessor, `change_handle()` (mirrors `read_ledger_handle`).
3. `tools/fs/write.rs` and `tools/fs/edit/mod.rs` — thread a `ChangeLedgerHandle` into the blocking worker; call `record_change(target, existed, previous, post_sha)` after `atomic_persist`.
4. `tools/mod.rs` — export `session_changes`.
5. `agent/runner.rs` — `pub async fn workspace_diff(self, path: Option<&str>) -> anyhow::Result<Vec<DiffOutcome>>` delegating to `session_changes` under `spawn_blocking`.

**TUI**
6. `ui/command.rs` — `DIFF_COMMAND`, `ArgumentSchema::OptionalText`, `ParsedArgument::Text(String)`, parser arm, palette arm.
7. `ui/command/builtins.rs` — register `/diff` (`OptionalText`, "show this session's workspace changes").
8. `ui/command/dispatch.rs` — `DispatchPlan::Diff(Option<String>)`, `/diff` case → `UiEffect::Diff { path }`.
9. `ui/contract.rs` — `UiEffect::Diff { path: Option<String> }`; `UiCommand::DiffScanned(Vec<pluto_engine::tools::DiffOutcome>)`.
10. `runtime/effects.rs` — `spawn_diff` (session-registered task) calls `runner.workspace_diff`, delivers `UiCommand::DiffScanned`.
11. `ui/state.rs` — `reduce_command` arm for `DiffScanned` → `model.cement_session_diff(outcomes)`.
12. `ui/screen.rs` — `cement_session_diff`: empty → `Notice("No workspace changes this session.")`; single `NotTracked` → `Notice("No changes to <path> this session.")`; else per-path `ToolComplete` (report JSON or `Error` block).
13. `ui/toolview.rs` — extract `mutation_view`; add `diff` name support in `tool_view`/`is_truncated`; `diff_report_json(...)`.
14. `runtime/headless.rs` — `--diff <path>` option; after the terminal event, record `EventData::SessionDiff { path, added, removed, diff, truncated }` so the mock scenario can assert the rendered hunks. Legitimate headless surface (same engine query as the TUI).

**Tests**
- `session_changes.rs`: created→`create` diff (hunks dropped); modified→`modify`; baseline never overwritten on later mutations; `PathGone`; `ChangedOutside` (write to disk after the tracked mutation); `Binary`; `NotTracked`; `TooLarge`; `Unreadable` (rm parent perms where cheap). `run_all` sorted, per-file error rows.
- `context.rs`/tool integration: a real `write_file` then `edit_file` through `execute_call` records one entry whose diff later renders against the session-floor baseline, not the mid-session state; a `/diff` after both shows full from-session delta.
- `toolview`: `tool_view("diff", …)` yields mutation headline `diff? / path +N -M` and a `Body::Diff`; `is_truncated("diff")` tracks `diff_truncated`.
- `dispatch.rs`/`command.rs`: `/diff`, `/diff <path>` → effect; `/diff a b` → `ExtraArguments`.
- `state.rs`/`screen.rs` renderer: reduce a scanned payload → cemented blocks → `render_cemented_item` text contains path and `+`/`-` rows; empty → the "No workspace changes" notice.
- Update the `commands().len() == 13` assertion to 14.
- **mock_headless**: a scripted model turn executes a real `edit_file`/`write_file` against the temp workspace, run completes with `--diff <path>`, and the assertion reads the real diff hunks from the recorded headless output. (The file edit is real tool+engine+FS; the `mock` is only the driver.)
- No tmux test: `/diff` is pure slash-dispatch/reducer/renderer, no key routing or restart.

**Gate order** (implementer): write `docs/plans/done/SESSION_DIFF_PLAN.md` first, then engine → tools → bookkeeping/runner → CLI plumbing → TUI rendering → headless → tests. Then:
`cargo test -p pluto-cli`, `cargo test -p pluto-tui --all-features --all-targets`, `cargo test -p pluto-cli --test mock_headless`, `rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src` (clean), `PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants` (touches cement/expand — not layout, but run it), `cargo check -p pluto-cli -p pluto-tui --all-targets`, `cargo clippy …`, `cargo fmt --check`.

**Fail-proofing (mutation from the code, not the bug list)**: the "baseline is captured once, never refreshed on a later mutation" invariant is the code-shaped trap. A deliberate mutation that updates baseline on every edit would make `/diff` render only the *last* mutation's delta instead of the session floor → a unit test asserting the full-session diff fails. A second: drop the `digest != last_digest` comparison and the `ChangedOutside` test fails (a bash/external overwrite shows a misleading diff instead of the error). The headless scenario asserts real hunks, so a capture-only-in-report / missing `record_change` wiring fails end-to-end.

## Implementation Plan

First milestone: write `docs/plans/done/SESSION_DIFF_PLAN.md` (the plan above, plus the ownership/baseline/error decisions and this verification), then land code in dependency order — engine module → `record_change` hooks in `write`/`edit` → runner query → CLI schema/dispatch/effect/`UiCommand` → `Screen::cement_session_diff` → `toolview` diff rendering → headless `--diff` → tests. Fix the `tests/…/len()==13` count and re-run the whole gate green before handing off.

## Implementation Plan

Hierarchical, decision-complete, ready to execute:

**Ownership (decided and stated)**
- Engine owns change *capture* (ledger, baseline, last-digest), *composition* (diff against pre-session content), and *failure typing*. CLI owns *presentation* (dispatch, async fetch via `AgentRunner` only, transcript insertion, themed/collapsible rendering).
- No baseline is written to disk or the store; it is per-session in-market on the `ExecutionContext`, dropped when the session/app process ends, rebuilt on `/resume`, never touched by `/clear`.

**Directed modules (new)**
1. `pluto-engine/src/tools/session_changes.rs`
   - Types: `Baseline::{Created,String,TooLarge}`, `TrackedFile { baseline, last_digest }`, `ChangeLedgerHandle` (mutex-guarded map), `DiffError` (the six variants), `DiffOutcome { path: String, error: Option<DiffError>, diff: Option<FileDiff>, operation: "create"|"modify" }`.
   - `record_change(handle, path, existed, previous, post_digest)`: writes `Baseline` only if the path is new; `too-large` if `previous.len() > MAX_DIFF_INPUT_BYTES`; then always sets `last_digest`.
   - `render_all / render_one(handle, workspace, path?)`: read current bytes (UTF-8 → `Binary`; missing → `PathGone`; io → `Unreadable`), compare sha256 → `ChangedOutside`, baseline absent/too-large → `TooLarge`, else `unified_diff(baseline_or_empty, current)`; relativize path against `workspace`.
2. `context.rs`: add ledger + `change_handle()`.
3. `tools/fs/write.rs` & `tools/fs/edit/mod.rs`: capture after success using the already-computed `previous`/`text` and post-digest.
4. `tools/mod.rs`: `pub use session_changes::*`.
5. `runner.rs`: `workspace_diff(Option<&str>)` → `spawn_blocking(session_changes::render_*)`.

**TUI plumbing**
6. `command.rs` (`DIFF_COMMAND` + `OptionalText` + `ParsedArgument::Text` + parser arm), `builtins.rs`, `dispatch.rs` (`DispatchPlan::Diff` → `UiEffect::Diff`).
7. `contract.rs` (`UiEffect::Diff`, `UiCommand::DiffScanned`), `effects.rs` (`spawn_diff`), `state.rs` (`reduce_command` arm).
8. `screen.rs` `cement_session_diff`: cement `ToolComplete{name:"diff"...}` per file or a muted `Notice` for the no-change paths.
9. `toolview.rs`: `mutation_view` refactor; `diff` name branch in `tool_view`/`is_truncated`; `diff_report_json`.
10. `headless.rs`: `--diff <path>` → record `SessionDiff` event after the terminal event.

**Tests (with the two drawn mutations)**
- Engine: ledger capture + baseline-first-only, full-session diff against the floor (mutation: refresh baseline on every edit and watch it fail); `PathGone`/`Binary` /`TooLarge`/`Unreadable`/`ChangedOutside` (mutation: drop `last_digest` check and watch `ChangedOutside` fail)/`NotTracked`.
- CLI: parser/dispatch, `cement_session_diff` reducer, `tool_view("diff")` rendering.
- `server` mock_headless: real `edit_file` turn + ` --diff` → assert real diff hunks.
- Fix `commands().len()==13 → 14` and run the whole gate once green.

Docs + handoff readme updated; propagation of the proptest sweep run noted; `pluto-tui` boundary check stays clean.
