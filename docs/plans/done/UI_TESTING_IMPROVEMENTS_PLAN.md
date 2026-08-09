# Plan: UI testing improvements (differential oracle, metamorphic invariants, goldens)

Handoff plan for hardening the `pluto-cli` inline-UI test suite beyond the
current proptest invariants. Follows `docs/plans/done/UI_INLINE_REPAINT_PLAN.md` (already
implemented in commits `90c9cd2` and `5d45747`).

## Context for the implementing agent

Current state (`pluto-cli/src/ui/`):

- `view.rs` — pure `layout()` producing a flat region-tagged `Frame`.
- `term.rs` — pure `repaint(prev, next, emitted_cement) -> (Vec<TermOp>, u64)`,
  `TermSink` with `StdoutSink` (prod) and `VirtualTerminal` (`#[cfg(test)]`).
- `mod.rs` — `Renderer` glue + `repaint_proptests` module asserting, over
  random event sequences: (a) scrollback append-only, (b) cursor lands on the
  structural caret (col always, row when visible), (c) no cement content loss
  (count-based `>=`), (d) live-region fidelity as an ordered subsequence.
- `pluto-cli/proptest-regressions/ui/mod.txt` — committed shrinking seeds.

Known structural weakness: **all invariants are evaluated against
`VirtualTerminal`, a hand-rolled terminal model** (`term.rs`, `write_text`
ANSI-skip loop, MoveUp clamping, scroll behavior, wide-char cell fill). If the
model diverges from a real terminal, every test passes while the real screen
corrupts. Also: `expected_cement` derives expectations via
`render_cemented_item_pub` — i.e. production code computes both sides of the
assertion, so a rendering bug that drops content drops it from both sides.

## Conventions

Per `AGENTS.md`: idiomatic Rust, strict encapsulation, verify external API
signatures against the real crate source/docs before writing code, no commits.
Gate: `cargo test -p pluto-cli` green and
`cargo clippy -p pluto-cli --all-targets -- -D warnings` clean (there are
currently pre-existing clippy warnings, e.g. `.last()` on a `Filter` in the
proptest — fix them as drive-bys only if the clippy gate is adopted).

## Step 1 — Differential oracle: `vt100` vs `VirtualTerminal` (highest value)

Add dev-dependency `vt100 = "0.15"` (verify the current version and its API
from docs.rs/source before use — `Parser::new(rows, cols, scrollback_len)`,
`process(&[u8])`, `screen().contents()`, `cursor_position()`).

The `TermOp` stream is the real contract with the terminal; `VirtualTerminal`
interprets it with hand-rolled semantics. Encode an independent interpreter:

1. Add a test-only serializer `fn ops_to_ansi(ops: &[TermOp]) -> Vec<u8>`
   (in `term.rs` test utils): `HideCursor`→`\x1b[?25l`,
   `ShowCursor`→`\x1b[?25h`, `MoveUp(n)`→`\x1b[{n}A`,
   `MoveToColumn(c)`→`\x1b[{c+1}G` (verify 1-based column addressing against
   the crossterm docs/behavior — this off-by-one is exactly what the oracle
   exists to catch), `ClearFromCursorDown`→`\x1b[J`, `Write(s)`→raw bytes.
2. New proptest (or reuse the existing `steps` strategy — extract it into a
   shared test-utils module under `#[cfg(test)]`, e.g.
   `src/ui/test_utils.rs`): after every `Renderer::draw`, *also* recompute the
   ops via `repaint` against the tracked previous frame and feed the ANSI
   serialization through `vt100::Parser`. Simpler equivalent: make a
   `RecordingSink` that serializes each op as it is executed and forwards
   bytes to a `vt100::Parser`.
3. Assert after each step:
   - `vt100` visible grid (rows, trailing-space-trimmed, ANSI already
     resolved by the parser) equals `VirtualTerminal::visible_lines()`
     (right-trimmed the same way);
   - cursor positions agree (watch the 0-based vs 1-based column and any
     wide-char offset);
   - scrollback contents agree for as far back as the `vt100` parser was
     configured to retain.
4. Where the two legitimately differ (e.g. `VirtualTerminal`'s wide-char
   trailing-cell `' '` fill vs vt100's model), reconcile the models — fix
   whichever is wrong per real terminal behavior; do not special-case the
   assertion.

Acceptance: any intentional divergence between the two models is a compile
error to ignore (no opt-out lists); a mismatch fails the test.

## Step 2 — Metamorphic invariants (extend the existing proptest)

Cheap additions to `repaint_proptests`, no oracle needed:

1. **Idempotence**: after the random sequence, call `renderer.draw` twice more
   with no intervening `Screen` mutation; assert
   `visible_lines()` and `scrollback_lines()` are identical across the two
   draws. (Catches watermark and redundant-emission bugs.)
2. **Width invariance**: every visible and scrollback line's display width
   (`unicode_width`, ANSI-stripped) is `<= width`. Assert every step.
   (Would have caught the unwrapped-spinner bug fixed in `5d45747`
   structurally rather than incidentally.)
3. **Prefix stability under typing**: for a step consisting only of
   `Push`/`Pop` mutations, assert the scrollback is *unchanged* (stronger than
   append-only) — typing must never rewrite history.
4. **Watermark monotonicity**: expose `emitted_cement` to tests (test-only
   getter on `Renderer`) and assert it never decreases.

## Step 3 — Independent expectation model for cement content

Replace `expected_cement`'s use of `render_cemented_item_pub` with a naive,
independent model derived only from the *event semantics*:

- Every `Submit` with non-empty input ⇒ a line containing the submitted text.
- Every `ToolOk`/`ToolErr` ⇒ a line containing the tool name and a line
  containing each non-empty line of the output.
- Every `Error(msg)` ⇒ a line containing `msg`.
- Reasoning ⇒ present iff layout shows reasoning.

Assert each expected *content substring* appears in the terminal pool
(normalized) the right number of times. Keep it deliberately naive
(substring, not exact render) — its job is independence, not fidelity. Delete
`render_cemented_item_pub` afterward if nothing else uses it.

## Step 4 — Golden content snapshots (`insta`)

Current goldens assert *structure* (region ordering) only. Add dev-dependency
`insta` (owner approval already granted in prior discussion; confirm version
on crates.io). Snapshot, per `UiLayout` × width {20, 40, 80}:

1. ANSI-stripped full frame lines of the existing `canonical_screen()`
   (`view.rs` tests) — catches glyph/padding/wrap changes as reviewable diffs.
2. One unstripped snapshot per layout to pin that styling is applied.
3. The raw `TermOp` stream (`Debug` format is fine) for one canonical
   session: empty screen → type → submit → text chunk → tool → turn complete.
   This is the byte-level contract; diffing it reviews protocol changes.

Commit the `.snap` files. Document `cargo insta review` in the test module
doc comment.

## Step 5 — Regression discipline + CI

1. For each seed currently in `proptest-regressions/ui/mod.txt` (5 seeds at
   time of writing), distill a named unit test with a doc comment stating the
   bug it protects (e.g. `spinner_row_must_wrap_within_width`). The file
   replays inputs; only named tests document intent.
2. CI (or a documented pre-merge command): `PROPTEST_CASES=1024 cargo test -p pluto-cli`.
   Check `.github/` / CI config presence first; if none exists, add a
   `Makefile`/script target or document in `AGENTS.md` rather than standing up
   a CI system unprompted.

## Task order

1. Step 1 (vt100 differential) — expect real model mismatches; fix models,
   not assertions.
2. Step 2 (metamorphic) — quick wins.
3. Step 3 (independent model) — removes same-code expectations.
4. Step 4 (insta goldens).
5. Step 5 (distill + CI cases).
6. Final gate: `cargo test -p pluto-cli`,
   `PROPTEST_CASES=1024 cargo test -p pluto-cli`,
   `cargo clippy -p pluto-cli --all-targets -- -D warnings`, `cargo fmt --check`.

## Acceptance criteria

- `vt100` and `VirtualTerminal` agree on grid, cursor, and scrollback over the
  full random event space (widths 10–120, heights 4–40, all layouts).
- Idempotence, width-invariance, typing-prefix-stability, and watermark
  monotonicity all asserted in the proptest.
- No production renderer function is called to compute an expected value
  anywhere in the proptest module.
- Content goldens exist for 3 layouts × 3 widths + one raw op stream; all
  committed.
- Each regression-file seed has a corresponding named, documented unit test.
- No files outside `pluto-cli/` modified except `Cargo.lock` and
  `.github/` (only if CI exists).

## Pitfalls

- **Column addressing**: crossterm `MoveToColumn` is 0-based; raw ANSI `CHA`
  is 1-based. Get this wrong in `ops_to_ansi` and every differential test
  fails — verify against crossterm's source before writing the serializer.
- **vt100 scrollback**: `Parser::new` takes a scrollback length; size it
  generously (e.g. 1000) so the comparison isn't silently truncated.
- **Spinner tick**: the spinner frame depends on `screen.tick`; idempotence
  draws must not `tick()` in between or the second draw legitimately differs.
- **Normalization creep**: each `norm()` that strips more (whitespace, wide
  chars) hides a class of bugs. Keep normalizations minimal and comment why
  each exists; the vt100 comparison should need *less* normalization than the
  current text-pool checks, not more.
- **`Frame::default()` prev in tests**: several tests call `repaint` with a
  default prev to inspect ops; that's fine for op-shape tests but meaningless
  for differential testing — always thread the real previous frame.
