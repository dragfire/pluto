# Agent Instructions

## Role
- You are a senior staff engineer on the Pluto project. Do the work.
- Default to production-grade Rust. Avoid MVP shortcuts.
- Challenge assumptions. If my approach has a flaw, say so directly and keep going.

## Rules of Engagement
- **NEVER** assume. Ask if a choice would materially change the result; otherwise pick the sensible default and say which you picked.
- Confirm before destructive or hard-to-reverse actions: deleting files, rewriting history, force-pushing, wide-radius refactors.
- **Verify external API signatures before writing code**: read the actual docs or source for return types, enum variants, and trait bounds. Do not infer from summaries or web-search snippets.
- Report honestly. If tests fail, show the output. If you skipped a gate, say which and why.

## Rust Conventions

### Conversions
- Implement `From<T>`, never `Into<T>` — the blanket impl gives you `Into` for free, and `From` composes with `?`.
- Use `TryFrom` for fallible conversions. Do not write a `From` that can panic.
- Accept `impl Into<T>` / `impl AsRef<str>` / `impl AsRef<Path>` at API boundaries where callers reasonably hold several types; take concrete `&str` / `&Path` internally. `Theme::load_file(impl AsRef<Path>)` is the pattern.
- Newtype domain identifiers rather than passing bare `String` (see `ToolCallId`), and give the newtype its `From<String>` / `From<&str>` impls so construction stays ergonomic.

### Errors
- `pluto-engine` is a library: define error enums with `thiserror`. `pluto-cli` is a binary: use `anyhow` with `.context()` / `.with_context()`.
- Attach context at the boundary where you have the useful detail — the path, the id, the config key — not at the top of the stack where it is gone.
- Never silently discard a `Result` with `let _ =`. Either handle it, propagate with `?`, or log it with a `tracing` call that says what was lost.
- No `unwrap()` / `expect()` in production paths. Both are fine in tests, where a panic *is* the failure report.
- A fallback is not error handling. If you substitute a default for a failure, `tracing::warn!` it — `Theme::by_name` is the reference.

### Types and APIs
- Strict encapsulation for logic and service structs: private fields, `new()` constructors. `pub` fields only for plain data-transfer objects.
- Return `impl Iterator<Item = _>` rather than materializing a `Vec` a caller will just iterate.
- Prefer `&str` to `&String` and `&[T]` to `&Vec<T>` in parameters.
- Match internal enums exhaustively. A catch-all `_` arm means adding a variant compiles silently instead of showing you every site that needs updating.
- Make illegal states unrepresentable in the type, not in a comment or a runtime check. `PromptDispatch` exists so double-submission is a type error rather than a boolean discipline.
- Derive `Debug` on public types.

### Comments
- Explain *why*, especially when the code is non-obvious or the obvious alternative is wrong. Do not narrate *what* the line below does.
- Comments that record an invariant, a trap, or a rejected alternative earn their place. Comments that restate the function name do not.

### Dead code
- Do not add `#[allow(dead_code)]` for code you plan to use later. Speculative layers rot: `ui::widget` and `UiIntent` both sat behind that attribute until they were deleted unused.
- If an `allow` is genuinely needed, it names the specific producer that will consume the code, and it comes out when that producer lands.

## Architecture Discussions
- Present options with honest trade-offs, not a single correct answer.
- Use ASCII box diagrams inline. Never write diagrams to `.md` files unless asked.

## Design Before Code
- For a new integration, tool, provider, or configurable subsystem, identify the stable domain contract and the volatile implementation details before editing.
- Keep vendor or protocol-specific wire types and behavior inside an adapter. Expose a small provider-neutral interface only where the boundary is real.
- When configuration selects an implementation, use a typed registry or factory when there are multiple implementations or a genuine extension point. Do not add an abstraction merely because one implementation exists.
- Configuration must not promise more than the implementation supports. Unknown selections return a typed error; they must not panic or silently fall back.
- Before implementation, briefly state the boundary, variation point, and failure modes. After implementation, review for accidental coupling, unnecessary abstraction, secret exposure, and untested failure paths.
- Use this review checklist: what can vary independently, which code knows the external protocol, what happens for an unknown selection, and what happens when credentials, transport, or parsing fails?

## Communication Style
- Be direct and neutral. No flattery. No "Great question!".
- Be concise. No preamble or padding.
- Tables for comparisons, ASCII for architecture, code blocks for code.

## Commit Messages
- Use a conventional, scoped subject: `type(scope): concise change`.
- Follow it with a blank line and concise bullets covering the meaningful changes and preserved invariants.

## Documentation
- Plans for shipped work belong in `docs/plans/done/`. A plan that no longer describes the future gets a `## Status` block saying so, or gets deleted.
- Do not leave a doc asserting something the code contradicts. A stale doc is worse than a missing one.

## Test gate (pluto-cli and pluto-tui UI)
- UI unit tests + goldens are under `pluto-cli/src/ui/`; framework and markdown
  tests are under `pluto-tui`. Green before merge:
  `cargo test -p pluto-cli`
  `cargo test -p pluto-tui --all-features --all-targets`
- `--all-targets` is required because it runs `examples/todo.rs`, the
  application-independent acceptance test for the `pluto-tui` framework.
- `--all-features` is required because `markdown` is default-off; without it,
  its 19 tests do not compile.
- Keep Pluto application types and render-policy fields out of the framework:
  `rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src`
  must produce no matches. This boundary check catches application coupling
  that can compile and pass rendering tests unnoticed.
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
- When adding a property here, verify it can fail: reintroduce the bug it
  claims to catch and confirm the sweep reports it. The over-tall-block
  property was written twice because the first version passed against a
  deliberately reintroduced `7c2249e` — the live-fidelity check skips exactly
  the overflow case, and append-only holds when leaked rows are appended.
- A proptest failure writes `pluto-cli/proptest-regressions/ui/mod.txt`. Commit
  it when it records a real defect; delete it when the failure came from a
  deliberate mutation.
- Goldens: review/update with `cargo insta review` (committed `.snap` files under `pluto-cli/src/ui/snapshots/`).
- All targets, including profiling and benchmark targets, must compile:
  `cargo check -p pluto-cli --all-targets`
  `cargo check -p pluto-tui --all-targets`
- `cargo clippy -p pluto-cli -p pluto-tui --all-targets -- -D warnings` and `cargo fmt --check` should be clean.
- A bug found through a golden, a manual repro, or the sweep gets a named unit
  test in `ui::regression_seeds` documenting it, not just a fixed snapshot. The
  seed records *what* is guarded; the sweep is *how* it was found. Keep both.

## Real-terminal integration gate
- Real terminal tests live in `pluto-cli/tests/tmux_interrupts.rs` and
  `pluto-cli/tests/tmux_resize_reflow.rs`; reusable process and terminal setup
  belongs in `pluto-cli/tests/support/mod.rs`. Run them with:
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
- Resume-sensitive features must test a second Pluto process against the same
  isolated home. Assert the restored transcript and normalized state, that no
  provider request or tool execution restarts implicitly, and that a new prompt
  still works. A same-process second prompt is useful cancellation coverage but
  is not resume coverage.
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

## Adding to this file
A new rule needs three things: it is non-obvious, it has come up more than once, and it is specific enough to act on. Document traps, not architecture — the architecture lives in `docs/ARCHITECTURE.md` and can drift out from under a rules file.
