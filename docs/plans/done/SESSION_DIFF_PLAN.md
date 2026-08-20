# `/diff` — cumulative workspace changes for the current session

## Status

**Shipped** 2026-08-20. Implemented as described; the full gate is green
(`pluto-cli`, `pluto-engine`, `pluto-tui --all-features --all-targets`,
`mock_headless`, `cargo check --all-targets`, clippy `-D warnings`,
`cargo fmt --check`, the `pluto-tui` boundary check, and
`PROPTEST_CASES=1024 repaint_invariants` — 1024 cases, no regression file
written).

Two departures from the plan as written, both found while closing the gate:

- The plan's baseline-classification tests called `record_change` directly with
  a raw `TempDir` path. `ExecutionContext` canonicalizes `workspace_root`, and
  on macOS `/var` is a symlink to `/private/var`, so `strip_prefix` failed and
  every outcome degraded to `Unreadable` instead of `PathGone`/`TooLarge`. Fixed
  at the boundary: `record_change` now keys the ledger through `canonical_key`,
  which canonicalizes the *parent* and rejoins the file name, since a `Created`
  entry is recorded for a path that need not exist yet. Verified it can fail —
  removing that one line reproduces both failures.
- The `mock_headless` assertion read `event["event"]["kind"]`. `run.events`
  holds the already-unwrapped inner event, so `kind` is top-level there.

**Profiling gate:** inspected, no change required. `ui::profile.rs` builds its
workloads from `builtin_registry`, so the palette profiler picks up `/diff`
automatically, and the synthetic `diff` block renders through the existing
tool-block path that the render workloads already cover. `/diff` adds no
recurring hot path of its own — it runs once per invocation, off the keystroke
path, with the scan on a blocking task.

**Follow-up, since done:** `session_changes` recorded the invariant "the ledger
only ever holds workspace-resolved paths" in a comment, with a defensive
`Unreadable` branch behind it. That is now a `WorkspacePath` newtype
constructible only by `ExecutionContext`'s resolvers, so the invariant is in the
type. The work turned up more than the comment implied: `session_changes` held
its own `resolve_workspace_path`, a second copy of the confinement rules that
had to agree with `context.rs` — and `canonical_key` had made a third. All three
are now one resolver. See the `refactor(tools)` commit that follows this one.

## Goal

Implement `/diff`:

- Track which workspace paths the session's tools have created, modified, or
  deleted, and render a unified diff against their pre-session content on demand.
- `/diff` shows all changed paths; `/diff <path>` narrows to one. No changes →
  say so, don't render an empty view. Unknown path → a typed error block.
- Diff rendering goes in the transcript, themed and collapsible like tool
  output — reuse the existing diff rendering rather than writing a second one.

## Decisions (stated before editing)

### Engine vs. CLI ownership

The **engine owns** capture and composition:

- The change ledger, baseline storage, and the baseline-vs-current unified
  diff.
- All typed failure modes.
- *Where* capture happens: inside the blocking fs workers (so it holds the same
  per-path mutation lock the tool already holds) and via the shared
  `ExecutionContext` ledger.

The **CLI owns** presentation:

- Slash parsing/dispatch (`/diff`, `/diff <path>`).
- The async fetch via `AgentRunner` only (the UI layer never touches a store;
  `/resume`, `/permissions`, and `/provider add` already follow this rule).
- The transcript insertion and the themed/collapsible rendering, reusing the
  existing mutation/tool-block machinery.

```
                 ┌────────────── engine ──────────────────────────┐
                 │ ExecutionContext                                │
                 │   changes: Arc<Mutex<HashMap<PathBuf, Tracked>>> │
                 │   change_handle() -> ChangeLedgerHandle           │
                 │   session_changes::render_all / render_one        │
                 │ write_file.edit_file  hook capture (record_change) │
                 └────────────▲─────────────────────────────────────┘
                             │ AgentRunner::workspace_diff(Option<&str>)
                             │
                ┌────────────┼─────────────────────────────────────┐
   CI   dispatch(/diff) ─► UiEffect::Diff ─ spawn ─ runner ─fetch ─┐
        └─ UiCommand::DiffScanned ─► reducer cement_session_diff ──┤
           toolview: mutation view (colored diff) ◄── reused        │
   headless: pluto run --diff ─► runner ─► print/record diff        ┘
```

### Baseline location, bounding, pruning

- **In-memory, per-session, engine-owned**: stored on the
  `ExecutionContext` (which is already per-session and rebuilt for every
  non-interactive run and every `/resume` iteration). No baseline ever touches
  disk or the history store.
- **Bounded per path** at `diff::MAX_DIFF_INPUT_BYTES` (512 KiB, the same cap
  the existing diff tool applies). A file whose pre-session content exceeds the
  cap is tracked as `TooLarge` (path + last digest only, content not stored),
  so `/diff` still names it and reports the over-cap condition instead of
  either growing unbounded or silently dropping it.
- **Hard cap on tracked paths**: `MAX_TRACKED_PATHS` (1024) guards the map
  against unbounded growth in a very long session.
- **Pruning / lifetime**:
  - A fresh `ExecutionContext` per session run (built by `runtime::build` and
    `build_headless`) drops the whole ledger — correct, because "this session"
    means this session.
  - `/resume` builds a new `ExecutionContext`, so the baseline resets to that
    process's start, exactly as the tools' own read ledger does.
  - `/clear` does **not** clear the ledger: it resets the *visible transcript*,
    not the workspace's change history. Documented so the next reader does not
    confuse the two.

### Typed errors (`pluto_engine::tools::session_changes::DiffError`)

Six, because each is a materially different answer a user can act on:

- `PathGone` — a tracked path no longer exists on disk (deleted externally or
  by a later non-Pluto mutation).
- `Binary` — baseline or current bytes are not UTF-8 text (diffable content
  only).
- `TooLarge` — baseline exceeds the 512 KiB capture cap.
- `Unreadable` — the filesystem read failed for another reason (permissions,
  I/O).
- `ChangedOutside` — the current digest does not equal the tracked tool's last
  post-write digest. The file moved after the tracked tools last wrote it
  (a `bash`/external edit). Rendering a diff here would silently claim credit
  for an out-of-band change, so it is reported as an error instead.
- `NotTracked` — `/diff <path>` names a path this session's tools never
  touched.

Each per-path outcome carries `(relative path, error | FileDiff, operation)` so
the CLI can render a `✗`-badged error block or a themed diff block per file and
never draw an empty view.

### Capture respects the same confinement

`record_change` is only ever invoked inside the `write_file`/`edit_file`
blocking workers, on paths that already passed `resolve_write_target` /
`resolve_existing` and `revalidate_target` — all of which reject anything
outside the workspace root. The baseline content is the same bounded,
in-workspace byte the tool itself read (the `previous`/`text` value), never an
independent filesystem walk. A `bash` write to a path the fs tools never
touched is **not** captured — and `/diff` reports it as `ChangedOutside` the
moment its current digest differs from the last tracked post-write digest
(rather than pretending the session tracked it). Nothing outside the
workspace is ever captured or read.

### Rendering reuse

`Screen::cement_session_diff` cements one `LiveContent::ToolComplete {
name: "diff", … , status: Ok }` per changed path whose report is a mutation
report (`toolview::MutationReport` with `operation: "create" | "modify"`).

`toolview` gains a small mutation-view branch for the synthetic `diff` name,
sharing the existing `diff_rows`, `diff_color`, `mutation_rows`, and `tool_view`
body machinery, so each block gets the existing **colored + numbered +
collapsible** diff body (the `/expand` path and the `(diff truncated)` marker
included). This is the `done` requirement: one diff renderer, not a second one.

## File-by-file change list

**Engine**
1. `pluto-engine/src/tools/session_changes.rs` — new module: `ChangeKind`,
   `Baseline::{Created,String,TooLarge}`, `TrackedFile`, `ChangeLedgerHandle`,
   `DiffError`, `DiffOutcome`, `record_change`, `render_changes` /
   `render_change` (path resolution against `workspace_root`, UTF-8 gate,
   digest gate, `unified_diff` against the session floor, relativized path).
2. `pluto-engine/src/tools/context.rs` — add `changes` field and
   `change_handle()`.
3. `pluto-engine/src/tools/fs/write.rs` and `pluto-engine/src/tools/fs/edit/mod.rs`
   — capture after successful `atomic_persist`, using the already-held
   `ChangeLedgerHandle` and the already-computed `previous`/`text` + post
   digest.
4. `pluto-engine/src/tools/mod.rs` — export `session_changes::*`.
5. `pluto-engine/src/agent/runner.rs` — `workspace_diff(Option<&str>)`,
   delegating to `session_changes` under `spawn_blocking`.

CLI
- `pluto-cli/src/ui/command.rs` — `DIFF_COMMAND`, `ArgumentSchema::OptionalText`,
  `ParsedArgument::Text(String)`, parser arm, palette arm.
- `pluto-cli/src/ui/command/builtins.rs` — register `/diff`
  (`OptionalText`, "show this session's workspace changes").
- `pluto-cli/src/ui/command/dispatch.rs` — `DispatchPlan::Diff(Option<String>)`,
  `/diff` case → `UiEffect::Diff { path }`.
- `pluto-cli/src/ui/contract.rs` — `UiEffect::Diff { path: Option<String> }`,
  `UiCommand::DiffScanned(Vec<pluto_engine::tools::DiffOutcome>)`.
- `pluto-cli/src/runtime/effects.rs` — `spawn_diff` (session-registered task)
  calls `runner.workspace_diff`, delivers `UiCommand::DiffScanned`.
- `pluto-cli/src/ui/state.rs` — `reduce_command` arm → `model.cement_diff`.
- `pluto-cli/src/ui/screen.rs` — `cement_diff`: empty → a muted `Notice`
  ("No workspace changes this session."); single `NotTracked` → a muted
  `Notice`; else per-path `ToolComplete` (diff report or `Error` block).
- `pluto-cli/src/ui/toolview.rs` — extract `mutation_view`; add `diff` name
  support in `tool_view` / `is_truncated`; `diff_change_json`.
- `pluto-cli/src/runtime/headless.rs` — `--diff <path>` argument; after the
  terminal event, record `EventData::SessionDiff { … }` so the mock scenario
  can assert real hunks. A legitimate headless surface over the same engine
  query the TUI uses.

## Tests (with verify-it-can-fail mutations)

Engine (evolution units, including failure modes):
- Created file → `operation: "create"` diff (no hunk headers); modified →
  `modify`; the **session floor** is the baseline: a `write_file` then an
  `edit_file` of the same path renders the full create→current delta, not just
  the last mutation.
  **Mutation from the code**: refresh the baseline on every mutation instead of
  only the first, and this fails (it would render only the last edit's delta).
- `PathGone`, `Binary`, `TooLarge`, `Unreadable`, `ChangedOutside`, `NotTracked`,
  and `/diff <untracked-path>` reports `NotTracked` rather than an empty view.
- `render_all` sorts by path, and each failed path yields a per-file error row.
- A real `write_file` then `edit_file` through the tools records one entry whose
  diff renders against the session floor.

CLI:
- `ui/command`: `/diff` and `/diff <path>` parse; `/diff a b` → `ExtraArguments`.
- `ui/command/dispatch`: effect contains `path: Some/None`.
- `ui/screen` / `state`: reduce a scanned payload → cemented blocks →
  `render_cemented_item` text contains the path and `+`/`-` rows; empty →
  the "No workspace changes" notice.
- `ui/toolview`: `tool_view("diff", …)` produces a mutation headline and a
  `Body::Diff`; `is_truncated("diff")` tracks `diff_truncated`.

`mock_headless` (cost-free end-to-end, per `AGENTS.md`):
- Drive a scripted model turn that calls a **real** `edit_file`/`write_file`
  against the temp workspace; run completes with `--diff <path>`; assert the
  recorded headless `SessionDiff` event carries real, expected hunks.
  **Mutation**: a capture-only-in-report / missing `record_change` wiring fails
  this end-to-end, proving the wiring is real and not just unit-covered.

No tmux test: `/diff` is pure slash-dispatch / reducer / renderer; no key
routing and no process-restart behavior is involved, so the reducers already
cover it and a terminal test would only duplicate them.

## Re-verification

- `pluto-tui` boundary check stays clean (no `Screen`/`CommandRegistry`/
  `cement_live_separator`).
- A `write_file`/`edit_file` now writes two ledgers (read + change). Confirm the
  existing freshness tests (`an_appended_file_can_be_edited_without_rereading`,
  `concurrent_edits_to_one_path_do_not_lose_an_update`) still pass unchanged.
- Update the `commands().len() == 13` assertion to the new command count.
- Full green pass: `cargo test -p pluto-cli`, `cargo test -p pluto-tui
  --all-features --all-targets`, `cargo test -p pluto-cli --test mock_headless`,
  `PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants` (this touches
  cement/expand plumbing; not layout, but cheap to run), `cargo check -p
  pluto-cli -p pluto-tui --all-targets`, `cargo clippy -p pluto-cli -p
  pluto-tui --all-targets -- -D warnings`, `cargo fmt --check`.