# 01 — Baseline Benchmark

**Source doc:** §36, §42 Phase 8 (moved to first) · **Depends on:** nothing · **Gates:** everything

## Why first

The source document argues against itself twice — §36 (*"Do not assume the new architecture wins"*)
and §49 (*"The strongest proof is improved end-to-end coding task performance"*). Phases 1–6 are
substantial infrastructure; building them before there is a number to beat means discovering whether
it was worth it after the budget is spent.

**Phase 8 is also already most-built.** `pluto run` (`pluto-cli/src/runtime/headless.rs`) drives the
agent non-interactively and emits `pluto.events/v1` JSONL — `tool_started{id,name,args}`,
`tool_result{id,name,output,status}`, `usage{input_tokens,output_tokens}`, `terminal{status}`, each
with a sequence number and RFC3339 millisecond timestamp, schema pinned at
`docs/pluto.events.v1.schema.json`. Every metric §36 asks for is derivable from it.

**Outcome:** the §36 comparison table for today's grep/glob agent, committed to the repo.

---

## 1. `pluto run` gains A/B knobs

The harness must run the *same task* against *different agent configurations*. Three things are
hardcoded and must become flags:

| Flag | Replaces | Why |
|---|---|---|
| `--prompt <str>` | `--prompt-file` required (`headless.rs:153`) | runner holds prompts in memory |
| `--tools <a,b,c>` | hardcoded 6-name vec (`:184-196`) | **the A/B axis** |
| `--system-prompt-file <p>` | hardcoded string (`:206`) | 08's guidance must be swappable to be measured |
| `--trace <path>` | — | reserved for 07's exploration traces; validated but unused until then |

Rules: `--prompt` and `--prompt-file` are mutually exclusive, exactly one required. `--tools` names
are validated against `build_registry`'s output and **hard-fail** on an unknown name —
`build_registry` only `tracing::warn!`s (`tools/mod.rs:90`), and a benchmark that silently ran with
the wrong tool set produces a wrong answer, quietly.

**Do not change the event schema.** `pluto.events/v1` is documented, versioned, and pinned by
`headless_run_writes_public_events_without_secret_or_reasoning` (`:454`). Per-call durations come
from differencing `tool_started`/`tool_result` timestamps sharing an `id`; wall clock from
first-to-last record; turn count from `usage` record count. Nothing new needs emitting.

## 2. New crate `pluto-bench`

A workspace member with one binary — not a `benches/` target. The existing benches are Criterion
microbenchmarks of the renderer (`pluto-cli/benches/*`, `pluto-cli/src/ui/bench.rs`,
`docs/RENDERER_PROFILING.md`), a separate concern that should stay separate.

```
pluto-bench/
  src/main.rs      # arg parsing, orchestration, cost guard
  src/task.rs      # Task, TOML loading, workspace materialization
  src/runner.rs    # spawn `pluto run` per (task × variant × repeat), bounded concurrency
  src/metrics.rs   # pluto.events/v1 JSONL -> RunMetrics    <- the testable core
  src/report.rs    # markdown table (§36 shape) + machine-readable JSON
```

### Workspace materialization (`task.rs`)

Each run gets a fresh `git worktree add --detach <tmp> <rev>`, removed afterwards. The agent has
`bash` and `edit_file` and must not be able to dirty the developer's tree; a pinned rev is what makes
ground truth stable. `--state-dir` and `--events` go in a run-scoped temp dir **outside** the
worktree — `ensure_external_path` (`headless.rs:402`) already enforces this, so the runner conforms
rather than fights.

Teardown is `Drop`-based and idempotent, following the pattern in
`pluto-cli/tests/tmux_resize_reflow.rs` (which kills its tmux server on drop). A crashed run must not
leave worktrees behind; `main` also sweeps stale `pluto-bench-*` worktrees on startup.

### `metrics.rs` — the piece that carries the argument

```rust
pub struct RunMetrics {
    pub tool_calls_total: usize,
    pub tool_calls_by_name: BTreeMap<String, usize>,
    pub files_opened: BTreeSet<String>,       // deduped read_file targets
    pub files_opened_irrelevant: usize,       // files_opened \ expected_files
    pub source_bytes_loaded: u64,             // Σ tool_result.output.len() for read/search/list
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub turns: usize,                         // count of `usage` records
    pub wall_ms: u64,
    pub time_to_first_relevant_file_ms: Option<u64>,
    pub relevant_file_within_first_n_reads: Option<usize>,
    pub tool_durations_ms: BTreeMap<String, Vec<u64>>,
    pub terminal_status: TerminalStatus,      // Completed | Faulted | Cancelled | InfraFailure
}
```

`source_bytes_loaded` is the headline. §36 names `irrelevant source tokens / task` as the metric the
architecture must move. Bytes rather than tokens: exact, free, and monotonic in tokens — while the
`usage` records give true token counts alongside for calibration.

Extracting a target path from `tool_started.args` needs per-tool knowledge (`read_file` uses
`absolute_path`, `search_files` uses `pattern`/`glob`/`path`). Mirror the existing convention in
`pluto-cli/src/ui/toolview.rs:278` (`call_target`, with its serde-alias trick over a `STRUCTURED`
list) rather than inventing a second one, and take field names from the real arg structs
(`tools/fs/read.rs`, `tools/search.rs:29`).

**Robustness requirement:** a truncated, faulted, or cancelled event stream must still yield a
`RunMetrics` — a run that crashed halfway is data about the agent, not a parser error.

## 3. Task suite (`bench/tasks/*.toml`)

```toml
id            = "transcript-tool-rendering"
prompt        = "Where is tool call output rendered in the TUI, and what limits its height?"
repo          = "."
rev           = "5917437"        # pinned; ground truth is only stable against a fixed tree
kind          = "retrieval"      # retrieval | edit
expected_files = [
  "pluto-cli/src/ui/toolview.rs",
  "pluto-cli/src/ui/components/transcript.rs",
]
# kind = "edit" additionally takes:
# validate = "cargo test -p pluto-engine"
```

Start with ~20 **retrieval** tasks over pluto itself. The repo is present, ground truth is checkable,
and authorship is cheap. §41's success criterion is itself a retrieval claim — *"can get the agent to
the correct 3–5 source files"* — so retrieval tasks measure the thing being claimed. Add
`wildcard-matching-ts/` as a second, non-Rust workspace so the baseline isn't Rust-only.

Task authorship rule: **write the task from the question, then find the ground truth** — never derive
a task from files you already had open, which produces tasks whose answers sit where you last looked.

Edit tasks (`validate` shelling out to `cargo test`) are schema-reserved but need not be populated
in V0.

### Cost control

20 tasks × 3 repeats × 2 variants = 120 LLM runs. The runner prints an estimated run count and
requires `--yes`; supports `--tasks <glob>`, `--repeat N`, `--variant <name>`, `--concurrency N`.
LLM nondeterminism means N ≥ 3, and the report shows **median and spread, never a single sample**.

## 4. Retire `repomap`

`repomap/src/lib.rs` (132 lines) is a workspace member and a declared dependency of **both**
`pluto-engine` and `pluto-cli`, with zero `use repomap` anywhere. It concatenates the whole repo with
function bodies elided — precisely the global-map approach the source document argues against (§4,
§35). Delete the directory and both dependency lines; its `AstParser` trait and `@func_body` query
survive in git history and are re-derived, differently, in 04.

Separable from the rest of this document if you want a tighter diff.

---

## Files

**Modified** — `pluto-cli/src/runtime/headless.rs` (`RunArgs`/`parse_args` gain four fields;
`run_inner` reads the prompt from either source, builds a custom-agent tool filter from `--tools`,
reads the system prompt from `--system-prompt-file`); `Cargo.toml` (members: drop `repomap`, add
`pluto-bench`); `pluto-engine/Cargo.toml` and `pluto-cli/Cargo.toml` (drop the `repomap` dep).

**Added** — `pluto-bench/` (deps: `serde`, `serde_json`, `toml`, `anyhow`, `chrono`, `tempfile`;
argument parsing hand-rolled to match `headless.rs`'s existing style rather than pulling in `clap`
for one binary); `bench/tasks/*.toml`; `docs/BENCHMARK.md`.

**Deleted** — `repomap/`.

## Reuse

- `docs/pluto.events.v1.schema.json` — the contract `metrics.rs` parses against.
- `pluto-cli/src/ui/toolview.rs:278` (`call_target`) — existing convention for arg→target extraction.
- `pluto-engine/tests/agent_fsm_test.rs` — `MockProvider` (scripted `Vec<StreamEvent>` over
  `async_stream`) for driving an agent with no network.
- `headless.rs:454` — wiremock canned-SSE pattern.
- `pluto-cli/tests/tmux_resize_reflow.rs` — `Drop`-based external-resource teardown.

## Verification

1. **Metrics parser, offline.** Fixture JSONL under `pluto-bench/tests/fixtures/`: one clean
   completion, one `faulted` mid-run, one with a tool call whose `tool_result` never arrives. Assert
   exact `RunMetrics` for each. No API key needed; this is the core.
2. **Flag handling.** Unit tests in `headless.rs` mirroring
   `cli_values_override_runtime_configuration`: both prompt flags is an error, neither is an error,
   an unknown `--tools` name is an error, `--tools` actually narrows the registry.
3. **End-to-end, no network.** wiremock-backed test running one task through the real runner against
   a canned SSE stream containing a tool call; assert the report shows exactly one `read_file` and
   non-zero `source_bytes_loaded`.
4. **One real run.** `cargo run -p pluto-bench -- --tasks 'transcript-*' --repeat 1 --yes`. Confirm
   the worktree is created and removed, `git status` is unchanged, `git worktree list` is clean, and
   `bench/report.md` renders the §36 table.
5. **Full baseline.** All tasks, `--repeat 3`, baseline variant. **This output is the deliverable** —
   commit `bench/baseline.json` and `bench/report.md` so 09 has a reference.

## Out of scope

No repository model, cache, analyzer, or new agent-facing tools. This document ships a measuring
instrument and nothing else.
