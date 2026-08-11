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
- There is **no proptest in this workspace.** Earlier revisions of this file
  claimed a `PROPTEST_CASES=1024` sweep; that command is a no-op. `proptest` is
  not a dependency of any member, and `ui::regression_seeds` is a plain
  `#[cfg(test)]` module of named scenarios.
- Goldens: review/update with `cargo insta review` (committed `.snap` files under `pluto-cli/src/ui/snapshots/`).
- All targets, including profiling and benchmark targets, must compile:
  `cargo check -p pluto-cli --all-targets`
  `cargo check -p pluto-tui --all-targets`
- `cargo clippy -p pluto-cli -p pluto-tui --all-targets -- -D warnings` and `cargo fmt --check` should be clean.
- A bug found through a golden or a manual repro gets a named unit test in `ui::regression_seeds` documenting it, not just a fixed snapshot.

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
