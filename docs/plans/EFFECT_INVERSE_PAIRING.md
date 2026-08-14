# Pairing Effects With Their Inverses

## Status

Implemented. All three findings below are fixed in the tree; the "Rejected"
section records what was considered and deliberately not done, so the same
ground does not get re-surveyed. The one item left out of scope — the
swappable provider registry — has since shipped separately; see that section.

Companion to `ARCHITECTURE_CODE_QUALITY_REVIEW.md`, which tracks the same class
of finding from an earlier snapshot and is itself only partially implemented.
Nothing here supersedes anything there.

## Why

Prompted by *"A Programming Paradigm for Spatiotemporal Composability"* (Shi,
Zhang, Cui), which formalizes **revertible effects** — every context
transformation carries an inverse the runtime tracks — and names two costs that
turned out to be present here:

- §3.3.3, the ergonomic cost of threading context explicitly: *"every function
  in the call chain must accept and return the state parameter, even when it
  merely passes the state through unchanged."*
- §7.3, on hand-written cleanup: *"the inverse is an unenforced duty, decoupled
  from the operation, so that a forgotten one leaks resources silently."*

Pluto is not a plugin host and has no dynamic component graph, so the paper's
calculus and lifecycle machinery are not applicable and were not adopted. What
transferred is a lens, not a design.

## Findings

### 1. A nine-argument dependency thread through four signatures

The same nine dependencies were threaded verbatim through `handle_terminal_event`,
`handle_ui_message`, `execute_effects`, and `ExecuteContext::new`, each carrying
`#[allow(clippy::too_many_arguments)]`. `ExecuteContext` already *was* the
context object for that set, but it was destructured back into loose parameters
at every call site and rebuilt per effect batch.

Holding one long-lived `ExecuteContext` does not work: it borrows
`&mut ActiveRenderer`, and `run_app`'s own resize and repaint arms drive the
renderer directly between effect batches.

**Fixed** by splitting along the seam that already existed:

- `EffectDeps` — read-only for the life of the run (`runner`, `session_id`,
  `catalog`, `workspace`, control sender), built once, passed as `&EffectDeps`.
- `HostState` — written by effects (`renderer`, `active_theme`, `cli_state`),
  passed as `&mut HostState`. `renderer` stays reachable to the loop as
  `host.renderer`.

Each handler is now four parameters. All four `allow`s are gone, plus a fifth
in `renderer.rs` that was already stale (`ActiveRenderer::new` takes five
arguments, well under the threshold).

### 2. An unbounded mutation-lock map

`pluto-engine/src/tools/fs/mod.rs` held:

```rust
static MUTATION_LOCKS: OnceLock<Mutex<HashMap<PathBuf, MutationMutex>>> = OnceLock::new();
```

`mutation_lock` did `entry(path).or_default()`. Nothing ever removed an entry,
so one `PathBuf` + `Arc<Mutex<()>>` was retained per distinct path ever written
or edited, for the life of the process.

**Fixed** by a sweep, not by rescoping. `MutationLocks::acquire` drops entries
whose `Arc::strong_count` is 1 — the map's own reference and no caller's —
before inserting. Both the counts and the map are read under one guard, and a
caller holds its handle for the whole critical section, so a live lock cannot be
swept out from under one.

**The table stays process-wide, deliberately.** An earlier revision of this work
moved it onto `ExecutionContext` on the theory that the static made sessions in
unrelated workspaces contend. That was wrong: the map's guard is held only
across a hash lookup, and what a caller holds for its critical section is the
*per-path* mutex, so unrelated paths never waited on each other. The rescoping
bought nothing and cost correctness — a path is a process-wide resource, and two
`pluto-acp` sessions with overlapping workspaces would have got different
mutexes for one file and serialized nothing.

**A gap this uncovered.** Nothing in the tree tested the property the lock
exists for — that two concurrent edits to one path do not lose an update. The
lock had been present and untested, which is how the rescoping above got as far
as it did: every test then written inspected the *table* (retention, identity)
and `Arc::ptr_eq` is a proxy for the property rather than the property itself.
`concurrent_edits_to_one_path_do_not_lose_an_update` now drives two `edit_file`
calls on a multi-thread runtime and asserts both replacements survive. Without
the lock it fails on the first attempt with a clobbered read-modify-write
(`"XXX BBB"` instead of `"XXX YYY"`).

### 3. Two background tasks nobody owned

`RuntimeSession::own_task` exists to close exactly this gap; its doc comment
says *"an un-registered task is exactly the ownership gap this type exists to
close."* Three tasks were registered. Two were not:

- `bootstrap::spawn_catalog_refresh` — a network fetch plus a write to
  `models.toml`.
- The `AddProvider` effect — two network round trips plus a write to
  `~/.pluto/config.toml`.

On quit, `shutdown()` could report `all_clean()` while either was still running
and writing a file. The report was able to lie.

**Fixed** two ways, because the two sites reach the session differently:

- `spawn_catalog_refresh` now returns its `JoinHandle` (`Option`, since a fresh
  cache starts no task); it travels through `RunAppArgs` and is registered
  beside the other three. It also races the session's cancel signal, which is
  not optional: `shutdown` runs *before* `disable_raw_mode`, so a task that
  ignored the signal would hold the terminal in raw mode for the full 500 ms
  bound and then be reported as an unclean abort on an ordinary quit. Abandoning
  the fetch costs nothing — the refresh is for the next launch, and
  `models::store` writes through a temporary and persists.
- Effect execution cannot reach `&mut RuntimeSession`, so `TaskRegistrar` (an
  unbounded sender) carries handles out; `shutdown` drains it before joining.
  Unbounded because registering must never make an effect wait, and the volume
  is one message per background operation a user starts. The drain closes the
  receiver before reading it, so a registration arriving after the drain but
  before the join loop ends is refused and logged rather than queued behind a
  join that already happened — which would have been the same leak in a new
  place.

## Rejected

- **The paper's §4 calculus** — fibers, committed views, target/provider
  resolution, confluence. Pluto's tool and provider sets are fixed at compile
  time; there is no component graph for a lifecycle calculus to govern.
  AGENTS.md already records what speculative layers cost here (`ui::widget`,
  `UiIntent`, both deleted unused).
- **Coeffect isolation and interception** (§3.2.3) — no multi-tenancy.
- **Hot module replacement** (§5.2.2) — §6.4 of the paper concedes native code
  needs `dlopen`/`dlclose`. Not worth it for a single binary.
- **`Registry::register` silently overwriting a duplicate key**
  (`pluto-engine/src/registry.rs`) — the paper's §4.2 disjoint-provisions
  premise, but both call sites derive keys from a source unique by construction
  (config map keys; `Named::name()`). No live defect.
- **An optimistic-dependency-access fix in `AgentRunner`** — investigated and
  withdrawn. `resolve` already rejects an unknown provider at the moment the
  user asks rather than at first use, and the check in `validate_configuration`
  is a preflight. This was already right.

## Deliberately out of scope — since shipped

This section identified the swappable registry as *"the highest user-visible
value of anything the review turned up"* and left it for separate work. That
work has since landed (`feat/provider_onboarding`), so the description below no
longer matches the tree and is kept only for the reasoning that led to it.

`LlmProviderRegistry` was moved by value into `AgentRunner` and immutable
thereafter, so `/provider add` printed **"restart pluto to use it"** in two
places (`runtime/effects.rs`, `runtime/providers.rs`). This was §1.2.3's
coarse-grained workaround exactly — but making the registry swappable changes
`AgentRunner` ownership and is a feature, not cleanup.

What replaced it: `llm_providers` and `resolver` sit behind `RwLock` with a
single write path, `AgentRunner::reload_providers`, which swaps both together
because a resolver and the registry it resolves into are only meaningful as a
set. `runtime::reload_providers` rebuilds the provider half from a re-read
config. The TUI message is gone; `pluto providers add` keeps its own wording,
since that path really does end in a separate process.

## Prior art in the tree

Both fixed defects are cases of *not* using a discipline the codebase already
established. Worth copying rather than reinventing:

- `ProcessGroupGuard` (`pluto-engine/src/tools/bash.rs`) pairs acquisition with
  its inverse in `Drop`.
- `RuntimeSession` pairs `own_task` with a composite, *reporting* teardown —
  `ShutdownReport` distinguishes joined, aborted, and already-finished rather
  than swallowing the difference.

## Test level, and why no new end-to-end test

The 14 existing tmux tests are the end-to-end net for finding 1, and they are
real coverage of exactly what it touched: `tmux_interrupts` exercises key
translation, modal input precedence, cancellation, process-group cleanup, and
resume across a process restart — all through the handler chain that was
rewritten. All 14 pass unchanged. A new tmux test would re-prove the same path.

**No tmux test was added for finding 3, deliberately.** It would be a test that
cannot fail against the defect, which AGENTS.md forbids. Before the change the
task was detached and died with the process at exit; after, it races the cancel
signal and joins. Both exit promptly, and both writes in question
(`config::provider_section::append`, `models::store`) already go through a
temporary and persist, so neither can tear a file. What actually changed is that
`ShutdownReport` now accounts for the task instead of silently omitting it — a
property of the report, tested at the level the report lives at.

Note the earlier revision of this work made that claim while it was false: the
refresh task had no cancellation awareness, so quit waited out the full 500 ms
bound with the terminal still in raw mode. The cancel race is what makes
"both exit promptly" true rather than aspirational.

The one place a behavioral test was missing turned out to be finding 2, and it
was missing before this work as well. See above.

## Verification

Green at the time of writing:

- `cargo test -p pluto-engine` — 313 tests
- `cargo test -p pluto-cli` — 436 tests
- `cargo test -p pluto-tui --all-features --all-targets` — 79 tests
- `cargo check -p pluto-cli --all-targets`, `cargo check -p pluto-tui --all-targets`
- `cargo clippy -p pluto-cli -p pluto-tui -p pluto-engine --all-targets -- -D warnings`
- `cargo fmt --check`
- `PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants`
- `cargo test -p pluto-cli --test tmux_interrupts` — 11 tests
- `cargo test -p pluto-cli --test tmux_resize_reflow` — 3 tests
- Framework boundary check (`rg` for application types in `pluto-tui/src`) — no matches

No profiler or benchmark change was needed. `ui/profile.rs`, `ui/bench.rs`, and
`benches/` mention `ActiveRenderer` only in doc comments; they drive the reducer
and renderer directly and never construct the loop handlers, so no signature
they depend on moved.

Both new tests were confirmed to fail against a deliberate reintroduction of the
defect they guard (sweep removed; drain removed), per the AGENTS.md rule that a
property must be shown capable of failing.
