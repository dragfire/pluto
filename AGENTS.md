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

## Design-before-code
For any new integration, tool, provider, or configurable subsystem:

1. Identify what is stable and what is provider/vendor-specific.
2. Keep wire types and protocol details private to an adapter. A type named
   after one vendor that every vendor deserializes into is not an adapter type
   — `OpenRouterConfig` was the shape behind lmstudio and every custom
   endpoint before it became `EndpointConfig`.
3. Expose a small provider-neutral domain interface.
4. If configuration selects implementations, use a typed registry/factory.
   Classify a configured name into a closed enum **once**, and match it
   exhaustively; the same name compared with `==` at three call sites is three
   chances to forget one.
5. Unknown configuration must return a typed error; never panic or silently
   fall back. One unusable entry must not discard the usable ones beside it:
   collect per-item failures and report them.
6. Do not expose an extension point unless selection and failure behavior are
   real.
7. Keep secrets out of Debug, logs, errors, tool environments, and serialized
   output. State deliberate omissions from the credential-hiding list, or the
   next reader cannot tell them from oversights.
8. Before editing, state the boundary, the extension point, and the failure
   modes — in the plan or the PR, not silently to yourself. "I thought about
   it" does not satisfy this.
9. After editing, review the design for unnecessary coupling and accidental
   hardcoding. Check the direction of every new dependency: a module that
   *decides* something must not import the words from the module that only
   renders them.

## Rust Conventions

### Conversions
- Implement `From<T>`, never `Into<T>` — the blanket impl gives you `Into` for free, and `From` composes with `?`.
- Use `TryFrom` for fallible conversions. Do not write a `From` that can panic.
- Accept `impl Into<T>` / `impl AsRef<str>` / `impl AsRef<Path>` at API boundaries where callers reasonably hold several types; take concrete `&str` / `&Path` internally. `Theme::load_file(impl AsRef<Path>)` is the pattern.
- Newtype domain identifiers rather than passing bare `String` (see `ToolCallId`), and give the newtype its `From<String>` / `From<&str>` impls so construction stays ergonomic.

### Errors
- `pluto-engine` is a library: define error enums with `thiserror`. `pluto-cli` is a binary: use `anyhow` with `.context()` / `.with_context()`.
- One deliberate exception: `Tool::execute` returns `anyhow::Result`, so
  `pluto-engine/src/tools/` uses `anyhow` throughout. A tool's failure becomes
  a string for the model either way — `ToolError`'s `From<anyhow::Error>`
  collapses it at the registry boundary — so a typed enum per tool would buy
  nothing and cost every tool author a variant. This is the only place in the
  engine where `anyhow` is correct; it is written down so the next reader can
  tell it from drift.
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

## Tests written for a specific bug
Applies everywhere, not only to the proptest sweep below.

- Verify the test can fail: reintroduce the bug it claims to catch, confirm the
  test reports it, then restore. A test written against an already-fixed defect
  is a guess about what the defect was.
- Do not supply the value whose *use* is in question. A test shaped `f(g())`,
  where the defect is that `f` ignores `g`, proves only that `g` round-trips
  and passes against the bug it was written for. Drive the real entry point —
  the key handler, the reducer, the command — and assert what it emitted.
  Both tests guarding "the first model choice is saved" were written this way
  and both passed against the reintroduced defect.
- Match the test to the boundary the bug crosses. Three defects in the
  onboarding work were invisible to every unit test and caught only at the
  terminal: a loop started one step too early, a choice that was never
  persisted, and a first run that opened on an error. If a bug is only
  observable across a process, a restart, or real key routing, a unit test
  asserting the predicate is documentation, not a guard — write both and say
  which is which.
- Draw at least one mutation from the code, not from the list of bugs you
  already know about. Passing the rule above proves only that a test catches
  the defects you thought to reintroduce, and that list comes from the same
  assumptions that wrote the test — so it is blind in exactly the places the
  test is. Read the loop bounds, the comparison operators, and the slice
  indices, and mutate those instead. A non-exhaustive scan survived four
  rounds of "verify it can fail" this way, because every mutation tried was a
  defect already understood.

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
- The "verify it can fail" rule above applies to properties too, and here it
  bites hardest: a property can pass for a reason unrelated to what it claims.
  The over-tall-block property was written twice because the first passed
  against a deliberately reintroduced `7c2249e` — the live-fidelity check skips exactly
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
- Anything that must survive a restart — a resumed session, a persisted
  preference, a completed setup — must test a second Pluto process against the
  same isolated home. For resume, assert the restored transcript and normalized
  state, that no provider request or tool execution restarts implicitly, and
  that a new prompt still works; a same-process second prompt is useful
  cancellation coverage but is not resume coverage. For persisted state, assert
  the file *and* what the next launch does with it: a first model choice that
  was applied for the session only left the picker reopening on every launch
  forever, and the first session looked perfectly correct throughout.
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

## Feature unification: `-p` and `--workspace` are different builds

Cargo unifies features across a workspace build. `cargo test -p pluto-engine`
and `cargo test --workspace` therefore compile dependencies differently, and a
test can pass under one and fail under the other **with no flakiness involved**.

The live case: `agent-client-protocol`, `serde_with`, and `tree-sitter` each
enable `serde_json/preserve_order`. Built alone, `pluto-engine` gets
`serde_json::Map = BTreeMap` and re-serializing a `Value` sorts its keys. In a
workspace build — and in the shipped binary — it is an `IndexMap` that preserves
insertion order. Code that canonicalized JSON by round-tripping it through
`serde_json` was correct under `-p` and wrong in production; `cargo test -p`
agreed with it the whole time.

- Never settle a question about a dependency's behavior with a per-crate test
  run. If the answer depends on a feature, some other crate may be enabling it.
- Do not rely on `serde_json` map ordering for anything. Sort keys explicitly
  where order matters.
- Run `cargo test --workspace` before merging. The per-package gates below are
  necessary but do not build what ships.

`pluto-tui`'s `theme::tests::studio_role_lists_cover_every_shipped_role` is a
standing example: it passes under `-p pluto-tui` and fails under `--workspace`,
for exactly this reason.

## Adding to this file
A new rule needs three things: it is non-obvious, it has come up more than once, and it is specific enough to act on. Document traps, not architecture — the architecture lives in `docs/ARCHITECTURE.md` and can drift out from under a rules file.
