# Agent Instructions — pluto-cli

Scoped rules for this crate. The repo-wide rules in ../AGENTS.md still apply.

## Test gate (pluto-cli UI)
- UI unit tests + goldens are under `pluto-cli/src/ui/`. Green before merge:
  `cargo test -p pluto-cli`
- `pluto-tui` is gated alongside this crate, but its commands and their
  rationale live in `../pluto-tui/AGENTS.md`. Run that gate too when a change
  spans both.
- `ui::repaint_invariants` is a `proptest` sweep over
  (step sequence × width × height × layout). Run the heavy pass before merging
  anything touching layout, the driver, or scrollback planning:
  `PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants`
  It asserts five properties: scrollback is append-only, the emission watermark
  never rewinds, no row reaches the wrap-pending final column, live lines stay
  on screen in order, and **only cement reaches scrollback**. This sweep existed
  before, was deleted in `ee70a4f` along with the legacy renderer it was written
  against, and three of its properties each corresponded to a bug that shipped
  during its absence (`7c2249e`, `4686995`, `51b87bf`). Do not delete it
  alongside a harness again — port it.
- The "verify it can fail" rule in ../AGENTS.md applies to properties too, and here it
  bites hardest: a property can pass for a reason unrelated to what it claims.
  The over-tall-block property was written twice because the first passed
  against a deliberately reintroduced `7c2249e` — the live-fidelity check skips exactly
  the overflow case, and append-only holds when leaked rows are appended.
- A proptest failure writes `pluto-cli/proptest-regressions/ui/mod.txt`. Commit
  it when it records a real defect; delete it when the failure came from a
  deliberate mutation.
- Goldens: review/update with `cargo insta review` (committed `.snap` files under `pluto-cli/src/ui/snapshots/`).
- All targets, including profiling and benchmark targets, must compile:
  `cargo check -p pluto-cli --all-targets --features bench`
- `cargo clippy -p pluto-cli --all-targets --features bench -- -D warnings` should be clean.
- A bug found through a golden, a manual repro, or the sweep gets a named unit
  test in `ui::regression_seeds` documenting it, not just a fixed snapshot. The
  seed records *what* is guarded; the sweep is *how* it was found. Keep both.

## Cost-free end-to-end gate (mock model)

- The harness is `pluto-cli/tests/support/mock_llm.rs`; scenarios live in
  `pluto-cli/tests/mock_headless.rs`. Run with:
  `cargo test -p pluto-cli --test mock_headless`
- It scripts the *model* and keeps everything else production: real HTTP, real
  SSE parsing, real tool-call assembly, real agent loop, real tool registry,
  real sandbox. `crate::mock` replaces the driver instead and proves none of
  that, so the two are not substitutes.
- Prefer this over paying a provider for any behavior that is observable in the
  headless event log: tool dispatch, batched calls, tool failure and recovery,
  budget termination, approval denial, sandbox confinement. A property that can
  be asserted here should not be left to manual checking.
- Runs must stay hermetic. Every run gets its own workspace, state directory,
  **and `HOME`** — headless Pluto reads `$HOME/.pluto/config.toml`, and a test
  that inherits the developer's config passes or fails on what they did
  yesterday. `headless_denies_missing_sandbox_and_records_the_reason` was
  written that way and broke the day a sandbox backend was added.
- Never choose a port in the test and pass it to a spawned server. `--port 0`
  and read the announced port back: picking one first races with every other
  process, and under parallel load the probe connects to a squatter while the
  real request fails as a transport error. That flake cost a debugging cycle
  here; do not reintroduce it.
- A sandbox assertion needs a *control* in the same run. "The credential read
  failed" is satisfied by a command that never executed, by a profile that would
  not compile, and by a file that was not there. Assert alongside it that a
  workspace read succeeded and that the sentinel value is absent — and keep the
  sentinel a real file, readable from outside the sandbox.
- Platform-gate what is verified rather than adapting the expectation. The
  Seatbelt tests are `#[cfg(target_os = "macos")]` because bubblewrap has never
  been executed; a per-platform expectation would let the Linux path claim
  coverage it does not have.

## Real-terminal integration gate
- Real terminal tests live in `pluto-cli/tests/tmux_interrupts.rs`,
  `tmux_resize_reflow.rs`, `tmux_task_panel.rs`, `tmux_plan_handoff.rs`,
  `tmux_terminal_conformance.rs`, and `tmux_background.rs`; reusable process
  and terminal setup belongs in `pluto-cli/tests/support/mod.rs`. These six
  are the only `pluto-cli` integration targets `cargo xtask fast` does not
  run — they are about 31 of the 32 seconds the rest of that directory costs.
  `xtask`'s `CLI_TERMINAL_TESTS` names them, and the gate fails if a new `tests/*.rs`
  file appears in neither that list nor the `cli process tests` step. Run them
  with:
  `cargo test -p pluto-cli --test tmux_interrupts -- --nocapture`
  `cargo test -p pluto-cli --test tmux_resize_reflow -- --nocapture`
- For every new interactive feature, decide whether a tmux test adds coverage
  that reducer, actor, provider-parser, or renderer tests cannot. Add one when
  correctness depends on real key translation, modal input precedence,
  terminal-native scrollback/reflow, process lifecycle, process-group cleanup,
  graceful exit, persistence across process restart, or coordination between
  two or more of those boundaries. Do not duplicate behavior already proven
  below the terminal boundary merely to increase the E2E count.
- State-transition E2E tests must assert the contract on both sides of the
  transition: durable transcript content, visible busy/idle state, composer
  availability, external side effects, and whether follow-up provider or tool
  work did or did not start. A pane merely containing expected text is not
  sufficient evidence that the application reached the correct state.
- Cancellation coverage must be reconsidered when adding an agent state, a
  long-running operation, or a modal that intercepts Escape. Cover the
  materially distinct behavior: provider cancellation, partial-stream
  persistence, approval rejection versus whole-turn cancellation, tool/task
  abortion, descendant-process death, post-cancel reuse, and resume without
  replaying cancelled work. Use focused engine tests where no terminal boundary
  is involved and tmux tests where keyboard routing or restart behavior matters.
- Anything that must survive a restart — a resumed session, a persisted
  preference, a completed setup — must test a second Pluto process against the
  same isolated home. For resume, assert the restored transcript and normalized
  state, that no provider request or tool execution restarts implicitly, and
  that a new prompt still works; a same-process second prompt is useful
  cancellation coverage but is not resume coverage. For persisted state, assert
  the file *and* what the next launch does with it: a first model choice that
  was not persisted left the picker reopening on every launch forever, and the
  first session looked perfectly correct throughout.
- Synchronize tmux actions by polling for observable readiness at the shared
  40 ms interval. Do not type before the editable composer or target modal is
  visible, do not use fixed stabilization sleeps, and include the last pane
  capture plus relevant process/request state in timeout failures.
- Missing tmux may skip locally with a clear reason but is a hard failure when
  `CI` is set. CI must install tmux; do not weaken the availability check to
  accommodate a workflow regression.

## Profiling and benchmark gate
- For every change affecting UI state transitions, rendering, input handling, command parsing, registries, palette behavior, or another interactive hot path, inspect:
  - `pluto-cli/src/ui/profile.rs`
  - `pluto-cli/src/ui/bench.rs`
  - `pluto-cli/benches/`
- Determine whether the change:
  - adds or removes a user interaction or render state;
  - changes a production API used by profilers;
  - introduces allocations or registry traversal on a hot path;
  - changes expected terminal repaint volume;
  - invalidates an existing benchmark workload or comparison.
- If affected, update or add a production-equivalent profiling workload. Profilers must use the same injected dependencies and public execution paths as production; do not use test-only compatibility helpers.
- If no profiler change is needed, explicitly state why in the handoff.
- Changes are incomplete if profiling or benchmark targets no longer compile, or if a new recurring hot path has no representative workload.

