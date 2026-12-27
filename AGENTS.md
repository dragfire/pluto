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
- Comments are optional. Add one only where the code needs clarification: a
  non-obvious constraint, an invariant, or the reason a plausible alternative is
  unsafe. Prefer clearer names and assertions when they can express the same
  information.
- Never narrate. A comment that restates the code below it MUST NOT be written.
- Default to one to three lines per implementation or test comment. Longer
  explanations must be necessary to preserve correctness, such as a subtle
  safety argument or protocol constraint; do not compress essential reasoning
  merely to meet the default.
- In tests, let the name state the behavior and assertions state the result.
  Comment only on non-obvious fixture choices or coverage limits. For example:
  "Change only height so missing rows cannot be explained by rewrapping."
  Do not retell setup, actions, assertions, or the implementation above the test.
- State the constraint, not the debugging history. Investigation narratives,
  mutation-run results, and accounts of how a bug was found belong in the PR.
  Keep a rejected alternative in code only when its reason still constrains
  future edits, and state that reason briefly.
- Keep claims within the evidence. Explain the specific boundary a test covers;
  do not claim "only a real terminal can catch this" or "loss is unrecoverable"
  unless that limitation has been established.
- Use `//` for implementation and test rationale. Use `///` for an item's API
  contract, not merely because the comment sits above a function or test.

### Dead code
- Do not add `#[allow(dead_code)]` for code you plan to use later. Speculative layers rot: `ui::widget` and `UiIntent` both sat behind that attribute until they were deleted unused.
- If an `allow` is genuinely needed, it names the specific producer that will consume the code, and it comes out when that producer lands.

## Architecture Discussions
- Present options with honest trade-offs, not a single correct answer.
- Use ASCII box diagrams inline. Never write diagrams to `.md` files unless asked.

## Communication Style
- Be direct and neutral. No flattery. No "Great question!".
- Be concise. No preamble or padding.
- Short sentences.
- RFC 2119 keywords for obligations: MUST, MUST NOT, SHOULD, SHOULD NOT, MAY.
- Tables for comparisons, ASCII for architecture, code blocks for code.

## Commit Messages
- Conventional, scoped, imperative subject: `type(scope): add X`.
- Body only for a fact the diff cannot show. A body that restates the diff MUST
  be dropped.

## Documentation
- Plans for shipped work belong in `docs/plans/done/`. A plan that no longer describes the future gets a `## Status` block saying so, or gets deleted.
- Do not leave a doc asserting something the code contradicts. A stale doc is worse than a missing one.

## Tests written for a specific bug
Applies everywhere, not only to the `repaint_invariants` proptest sweep in `pluto-cli/AGENTS.md`.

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

## Test and profiling gates
Gate commands and their rationale are scoped to the crate they guard, and load
when you touch it:

- `pluto-cli/AGENTS.md` — UI unit tests and goldens, the `repaint_invariants`
  proptest sweep, the mock-model end-to-end gate, the tmux real-terminal gate,
  and the profiling and benchmark targets.
- `pluto-tui/AGENTS.md` — framework test gate and the application-coupling
  boundary check.

Read the relevant one before merging a change to that crate. Regardless of
which crate you touched, `cargo test --workspace` (see below) and
`cargo fmt --check` must be clean.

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
- Run `cargo test --workspace` before merging. The per-crate gates are
  necessary but do not build what ships.

The hazard is live, and a test can be written to sit on the wrong side of it.
`every_reserved_key_is_reported_at_once_and_in_a_stable_order`
(`pluto-engine/src/providers/openai.rs`) guards a `sort()` over the keys of a
`serde_json::Map`. With the `sort()` removed, the test still passes under
`cargo test -p pluto-engine` — the map is a `BTreeMap` there and sorts for free
— and fails only under `--workspace`, where it keeps insertion order. A
mutation check run per crate would have called that line dead.
(`pluto-tui`'s `studio_role_lists_cover_every_shipped_role` was the earlier
example; it has since been fixed to sort explicitly, and passes under both.)

## Adding to this file
A new rule needs three things: it is non-obvious, it has come up more than once, and it is specific enough to act on. Document traps, not architecture — the architecture lives in `docs/ARCHITECTURE.md` and can drift out from under a rules file.
