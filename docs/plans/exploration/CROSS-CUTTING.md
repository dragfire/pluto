# Cross-Cutting Concerns

Standards that apply to every document in this program. Written once here rather than repeated.

---

## 1. The output contract every tool must honour

`pluto-engine/src/tools/search.rs` already establishes pluto's contract for bounded tool output, and
its module doc explains why it exists: *"bash bounds each stream by dropping its middle, so a search
with many hits loses results that can never be recovered."* Every explore tool follows it:

1. **Truncate at the end, never the middle.**
2. **Always emit a summary footer**, even for zero results — `search.rs:89` notes a bare result list
   cannot distinguish "no matches" from "searched nothing".
3. **Report a resume cursor** when truncated, and make the walk deterministic
   (`builder.sort_by_file_path(Path::cmp)`) so the cursor names a stable position.
4. **Reserve the footer's bytes up front** (`summary_reserve`, `search.rs:289`) so the summary can
   never be the thing that overflows the budget.
5. **A truncation that reported nothing is an error**, not a cursor that loops forever
   (`search.rs:219`).

Budgets come from `ctx.policy().max_output_bytes()`, never from a constant.

## 2. Concurrency

Tool calls within one turn run **truly concurrently** — `AgentRunner::spawn_tool_task` spawns one
task per call (`pluto-engine/src/agent.rs:1108`), and a recent commit ("make a turn's independent
calls actually arrive together") made this the normal case. Therefore:

- All shared exploration state is `Send + Sync`, held as `Arc<...>`, with interior mutability.
- Prefer `tokio::sync::RwLock` over `Mutex` for the session graph: reads (search, inspect)
  dramatically outnumber writes.
- **Never hold a lock across an `.await` that does I/O.** Copy out what's needed, drop the guard,
  then work.
- Lock ordering, where more than one is held: `repo` → `cache` → `session`. Document any exception.
- CPU-bound and blocking-filesystem work goes through `tokio::task::spawn_blocking`, as
  `search.rs:82` already does. Parsing a file is CPU-bound; it must not run on the async runtime.
- **Single-flight** every cache miss: two concurrent calls that need the same unparsed blob must
  produce one parse. The existing per-path lock map in `pluto-engine/src/tools/fs/mod.rs:154` is the
  shape to copy — but unlike that one, ours must be garbage-collected (it is currently a
  process-global `HashMap` that never shrinks).

## 3. Sandboxing

Non-negotiable, and easy to get wrong in a crate that walks the filesystem on its own:

- Every path the engine touches resolves through the same rules `ExecutionContext` enforces
  (`pluto-engine/src/tools/context.rs`): canonicalize, reject `..` components, reject anything not
  under the workspace root, and reject symlinks that escape (there is a test for each at
  `context.rs:226-317`).
- `pluto-explore` does not get to bypass this. It receives an already-canonicalized root and
  re-validates every path it derives from a walk before reading it.
- Cache artifacts are keyed by content hash and store **no absolute paths** — a cache shared between
  workspaces must not leak one workspace's layout into another's results.
- Nothing from the cache is ever executed, `eval`'d, or interpolated into a shell command.

## 4. Error handling

- `anyhow::Result` at tool boundaries (matching every existing tool); typed errors
  (`thiserror`) inside `pluto-explore` so callers can distinguish *"budget exhausted"* from
  *"file unreadable"* from *"parser failed"*.
- **Partial results beat errors.** A budget-exhausted exploration returns what it found plus a
  `budget_exhausted: true` flag; it does not return `Err`. §22 is explicit: *"Do not turn these into
  immediate hard failures."*
- **Never panic.** `repomap/src/lib.rs:25` currently does `Query::new(...).expect("Invalid Query")`
  and `.expect("Query must contain a @func_body capture")`. Queries in `pluto-explore` compile once
  into a `OnceLock` at startup, and a compile failure disables that language with a `tracing::error!`
  rather than taking down the agent mid-turn.
- Errors surfaced to the model are actionable. `context.rs:111` sets the standard: a failed path
  resolution names the workspace root in the error so the model recovers on its next call instead of
  shelling out to `pwd`.

## 5. Observability

Two distinct channels, do not conflate them:

- **`tracing`** for operator debugging. The codebase has only ~25 call sites today, none on tool
  dispatch. Add `#[tracing::instrument]` spans on `search`/`inspect`/`references` with the query,
  scope, result count, cache hit/miss, and elapsed time. Log file goes to
  `ProjectDirs::data_dir()/logs` (`bootstrap.rs:38`).
- **Exploration traces** (§35) for *evaluating retrieval quality*. Structured records of every
  retrieval decision — query, scope, candidates returned, candidates the agent then acted on. These
  feed 09, so they are a product feature, not a debug aid. Written as JSONL alongside the session,
  and in headless mode they must not violate the `pluto.events/v1` schema — emit them to a separate
  `--trace` file rather than inventing new `kind` values.

**Never log file contents, prompts, or provider credentials.** The headless test at
`headless.rs:454` asserts neither the API key nor reasoning text reaches the event file; hold the
trace log to the same standard.

## 6. Configuration

Everything new is off by default until 09 passes, and is gated by mechanisms that already exist:

- Tool availability: `[tools] enabled` in `config.toml` (`pluto-engine/src/tools/mod.rs:83`).
- Engine settings: a new `[explore]` section — cache size budget, cache path override,
  `max_files_parsed`, `max_graph_nodes`, and an `enabled` master switch.
- `build_registry` currently only `tracing::warn!`s on an unknown tool name (`tools/mod.rs:90`).
  Leave that behavior for the TUI, but the benchmark runner hard-fails on it (01) — a benchmark that
  silently ran with the wrong tool set produces a wrong answer, quietly.

## 7. Testing standards

Follow the patterns the repo already uses well:

- **Pure-function tests first.** `pluto-engine/tests/agent_fsm_test.rs` splits into pure
  `transition()` assertions and `#[tokio::test]` integration over the real loop. `classify()`,
  ranking, symbol-key generation, and the scope ladder are all pure and get exhaustive table tests.
- **Fixture repositories** under `pluto-explore/tests/fixtures/` — small, hand-written Rust trees
  with known symbol layouts, committed to the repo. Git-dependent tests build a repo in a `TempDir`
  with `git init` rather than depending on pluto's own history.
- **Golden files** for analyzer output. A `BlobArtifact` for a fixture file is snapshotted with
  `insta` (already a dev-dependency, used across `pluto-cli/src/ui/snapshots/`). A query change that
  alters extraction then shows up as a reviewable diff instead of a silent behavior change.
- **Property tests** where the invariant is stronger than any example: same content ⇒ same
  `BlobId`; every byte range in an artifact is within the file; a resume cursor never skips or
  repeats a result. `proptest` is a new dev-dependency.
- **No network in tests.** `wiremock` for provider stubs (`headless.rs:454`), `MockProvider` for the
  agent loop.

## 8. Performance budgets

Numbers to hold the implementation to, measured on pluto itself (~40k LOC) and one large repo:

| Operation | Budget | Notes |
|---|---|---|
| `Repo::open` cold | < 300 ms | dominated by package discovery + git index read |
| `Repo::open` warm | < 50 ms | stat-cache hit path |
| Parse one 1k-line Rust file | < 15 ms | tree-sitter, single-threaded |
| Artifact cache hit | < 1 ms | SQLite point lookup on a hash |
| `search` narrow scope | < 200 ms | |
| `references` on a mid-sized symbol | < 2 s | includes candidate parsing |

The renderer already has a four-layer profiling setup (`docs/RENDERER_PROFILING.md`, Criterion +
iai-callgrind + DHAT). Reuse the Criterion layer for `pluto-explore` benchmarks; the deterministic
instruction-count layer is valuable here too, since parse throughput regressions are otherwise noisy.

## 9. Definition of done, per document

A phase is not done until: the deliverable API exists and is documented; unit and integration tests
pass; `cargo clippy --all-targets -- -D warnings` is clean; performance budgets above are met and
recorded; the phase's own verification section has been executed and its output pasted into the PR;
and no behavior visible to a user has changed unless the document says it should.
