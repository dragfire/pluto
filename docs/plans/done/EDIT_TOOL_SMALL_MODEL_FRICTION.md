# `edit_file` friction for small models

## Status

**Shipped** on `fix/edit_tool`. All six items implemented; the five open
questions were settled as recommended:

| Question | Decision |
| --- | --- |
| Item 4 probe order | Partial-anchor runs *after* whitespace drift. |
| Item 5 scope | One-or-many `edits` only; top-level `old_text` stays a hard failure. |
| Item 6 revision-only reads | Allowed, as a named `Trust::Revision` state. |
| Item 6 window bounds | Deferred; the message says "read as a window only" without line numbers. |
| Mock-headless scenario | Not written — a scripted model asserts the script, not the retry economy. |

Two things landed beyond the plan as written:

- The item-2 resolved-hunks line excludes hunks named in an `Overlap`. They
  matched the file, but "re-send unchanged" is precisely what must not happen
  to them.

### Second pass

A review of the shipped branch found one data-loss defect and six gaps. All were
implemented on the same branch; **two were later reverted** for lacking the
evidence their kind of change requires — see `tests/evals/edit_file/README.md` for which
evidence goes with which claim. Of the three entries under **Rejected for now**
that this pass un-rejected, one is rejected again.

| Change | Note |
| --- | --- |
| Stage-time digest re-check | The lost-update *narrowing* — not a fix. `atomic_persist` re-checked only the *caller's* optional digest, so the common path had no check at all between the read and the rename; `mutation_lock` is process-local and stops nothing outside it. Both `edit_file` and `write_file`'s append mode now pass the digest of the pre-image they derived their output from. The check runs in `stage`, so a writer landing between it and the rename in `commit` is still lost; a batch widens that interval because every file stages before any file commits. Closing it outright needs locking a rename-based commit cannot provide. |
| ~~Whitespace drift auto-applied~~ | **Reverted.** Shipped in the second pass, then cut: applying it rewrites bytes the model did not author on the strength of a normalized match, and no safety contract was written saying when that rewrite preserves meaning. The *diagnostic* remains — `Rejection::WhitespaceDrift` names the drifted span and the file's actual text — so the model is told what happened and decides itself. |
| Multi-file batches | `files: [{absolute_path, edits}]` via stage-then-commit: everything that can reasonably fail happens before any rename, so a batch that fails normally fails having written nothing. Not a transaction — a rename that fails after an earlier one succeeded cannot be rolled back, and `commit_all` reports which files landed instead. The single-file shape and its report are byte-for-byte unchanged. |
| Confusable/invisible characters | New `Rejection::Confusable` naming the codepoints. The one failure re-reading cannot fix, because the anchor and the file render identically. |
| Rejection telemetry | `tracing::info!` per rejection, keyed by a stable `Rejection::kind()`. There was previously no way to tell which of these changes was doing any work. |
| ~~Delimiter balance delta~~ | **Reverted.** Reported, never enforced, and never measured: neither its usefulness nor its false-positive rate was established, so it was a warning aimed at a model with no way to evaluate it. Cut rather than kept on the argument that it was cheap. |
| `preview: true` | Resolves and returns the diff without writing, and without refreshing the read ledger. |

Also corrected in this pass, both found by mutation testing rather than by
review:

- `mutation_lock` returns a non-reentrant mutex per path, so a batch naming one
  file twice deadlocked the worker. The duplicate check now lives in the
  function that would hang, and the lock list is deduplicated so liveness does
  not depend on that check at all.
- The drift locator's span began *after* the first line's indentation, because
  normalization drops whitespace at line edges. The two sides could not be
  compared line-for-line, and the prefix-arithmetic model it fed could not
  express tab-versus-spaces at all — the single most common reindentation.
- The window-only note is gated to the anchor-matching rejections
  (`Absent`, `Ambiguous`, `PartialAnchor`); a malformed batch or a stale digest
  has nothing to do with what the model was shown.

## Origin

A small model (DeepSeek V4 Flash) reported being sent down a wrong path by
`edit_file` mid-task and, acting on the tool's advice, overwrote
`pluto-cli/src/ui/model_picker.rs` from a stale read. The reported cause —
"a deletion hunk whose `new_text` is a prefix of the not-yet-edited file gets
misreported as already applied" — was verified against the source and is real.

Reading the module to confirm it turned up five further items in the same
family: diagnostics that are confidently wrong, diagnostics that are correct but
uninformative, and one trust gate that is currently decided by omission.

Scope is `pluto-engine/src/tools/fs/edit/` plus the two call sites in
`pluto-engine/src/tools/context.rs` and `pluto-engine/src/tools/fs/read.rs` that
the trust item touches. No changes to `write.rs`, the sandbox, or the registry.

## Design statement (AGENTS.md "Design-before-code")

- **Boundary.** `Rejection` (`edit/rejection.rs`) already owns every refusal and
  its recovery sentence, matched exhaustively with no `_` arm. Every diagnostic
  change below is a variant added or enriched there, never English invented at a
  throw site. `Trust`/`Verdict` (`edit/trust.rs`) already owns the "may anchors
  be matched at all" decision as a pure function. Both boundaries hold; this
  work uses them rather than adding a layer.
- **Variation point.** None is being introduced. There is one edit tool, one
  ledger, one trust table. No registry, no factory, no trait — adding an
  abstraction here because two diagnostics changed would be the speculative
  layer this codebase has deleted twice.
- **Failure modes.** Every item below is *itself* a failure-path change; the
  behaviors to state are what happens when a probe cannot conclude (fall through
  to the next probe, never guess), and what happens when the ledger holds a
  revision but no visible content (item 6).

## Items

Ordered as recommended for implementation. Items 1–4 change only diagnostics and
error rendering; the happy path is byte-identical.

---

### 1. `AlreadyApplied` fires on deletion hunks that were never applied

**Severity: highest.** A confidently-wrong diagnostic whose stated recovery is
`Recovery::DropHunk` — "Omit this hunk and retry the rest." A model that follows
it believes work landed that did not. This is the reported defect.

`edit/mod.rs:225`, `explain_missing_anchor`:

```rust
let mut applied = text.match_indices(new_text);
if let Some((at, _)) = applied.next() && applied.next().is_none() {
    return Rejection::AlreadyApplied { index, line: line_of(text, at) };
}
```

The probe's only evidence is "`new_text` occurs exactly once in the file." For a
deletion hunk — `new_text` a prefix, suffix, or any substring of `old_text` —
that string is still present in the **unedited** file at the anchor site, exactly
once. The probe fires on a file where nothing was applied.

Precondition worth stating so the fix is not over-scoped: reaching this function
means `old_text` did not match, i.e. the model's read was already stale. The
probe does not create the failure; it converts a recoverable "your anchor is
gone" into a confident "you are done here," which is the worse outcome.

**Fix.** An occurrence of `new_text` that is also contained in `old_text` is
indistinguishable from residual original content and proves nothing. Guard on
that and fall through:

```rust
if !old_text.contains(new_text) {
    // ... existing unique-occurrence probe
}
```

**Ordering fix, same item.** The already-applied probe runs before the
whitespace-drift probe, so a *drifted* deletion hunk is diagnosed as applied
rather than as drift. Move the drift probe first: it is the strictly more
informative answer when both would fire, and it echoes real file text the model
can re-anchor on.

**Note the empty-`new_text` case is already safe** and must stay that way:
`"".match_indices("")` yields a match at every position, so `applied.next()`
twice is `Some` and the probe declines. A refactor that special-cases empty
`new_text` would introduce the bug the guard above removes.

**Tests** (`edit/mod.rs::tests`, plus a named seed):
- Deletion hunk, `new_text` a prefix of `old_text`, stale anchor → error contains
  neither "already applied" nor `Recovery::DropHunk`'s sentence.
- Genuinely-applied hunk still reports `AlreadyApplied` — the existing
  `already_applied_hunk_is_named_as_such` must still pass unmodified.
- Drifted deletion hunk → `WhitespaceDrift`, not `AlreadyApplied`.
- Empty `new_text` against a non-empty file → not `AlreadyApplied`.

**Verify-it-can-fail** (AGENTS.md, mandatory): reintroduce the unguarded probe,
confirm each new test reports, restore. Additionally draw one mutation from the
code rather than from this list — e.g. flip `!old_text.contains(new_text)` to
`old_text.contains(new_text)`, or change the drift/applied probe order back —
and confirm the suite reports that too.

---

### 2. A failed batch does not say which hunks resolved

**Severity: high.** Highest value-to-risk ratio in this document.

`edit/mod.rs:335–395`: `diagnostics` is pushed only on failure, and `resolved`
holds every hunk that matched cleanly. When any hunk fails the call bails with
only the failures rendered. A five-hunk batch with one bad anchor returns one
message, and the model re-sends all five — the context-burn retry loop.

The information is already in `resolved` and is simply not rendered.

**Fix.** When `diagnostics` is non-empty and `resolved` is non-empty, append one
line naming the indices that resolved and stating they can be re-sent unchanged.
Atomicity is unchanged: nothing was written, and the guidance is to re-send, not
to omit.

Design note for the reviewer: this line is not a `Rejection` — it is not a
refusal and has no `Recovery`. It belongs in the bail-out formatting in
`edit_file`, not in the `Rejection` enum. Putting it in the enum would require a
variant with no recovery sentence, breaking that type's invariant.

**Tests:** three-hunk batch, middle anchor stale → error names indices 0 and 2 as
resolved and index 1 as the failure; single-hunk failure → no such line (nothing
resolved); all hunks fail → no such line.

---

### 3. `Ambiguous` reports a count but not locations

`edit/mod.rs:363` renders "old_text occurs N times." The stated recovery is
`Recovery::WidenAnchor` — "Extend old_text with surrounding context until it is
unique" — but the model has no information about *which* context distinguishes
the sites, so a small model widens by guessing and often re-collides.

**Fix.** Carry the line numbers of the occurrences on `Rejection::Ambiguous`
alongside the count and render them. Cap the list (the existing
`NEAR_MISS_ECHO_LIMIT` convention has precedent for capping echoed context; pick
a small fixed count such as 5 and say "and N more") so a one-line anchor matching
200 times cannot flood context.

`line_of` already exists and is boundary-safe. The `match_indices` iterator at
`mod.rs:355` is currently consumed by `.count()`; collect offsets instead.

**Tests:** anchor occurring three times → error names all three line numbers;
anchor occurring far more than the cap → error names the cap and says how many
more.

---

### 4. `Rejection::Absent` is a shrug

`edit/mod.rs:270`. When both probes decline, the model receives "old_text not
found" and nothing else. That is exactly the input that makes a small model
re-emit a near-identical anchor. The tool holds the whole file and can do better.

**Fix.** Before falling back to `Absent`, take the first non-blank line of
`old_text`; if that line (trimmed, compared against trimmed file lines) occurs
exactly once, report a new `Rejection::PartialAnchor` echoing the real
surrounding lines with numbers, recovery `ReAnchor`. If it occurs zero times or
more than once, `Absent` stands.

Reuses `line_of` and `elide`. New variant means `recovery()` and `describe()` get
new arms by construction — the enum's no-`_` invariant enforces it.

Reviewer question to settle: should the partial probe run before or after the
whitespace-drift probe? Recommendation is after — drift gives an exact span,
partial gives a heuristic one, and the more precise answer should win.

**Tests:** anchor whose first line exists uniquely but whose body has drifted
beyond whitespace → `PartialAnchor` with correct line numbers and echoed text;
anchor whose first line does not exist → `Absent` unchanged; anchor whose first
line occurs twice → `Absent` unchanged.

---

### 5. Argument-shape rigidity

`EditFileArgs` is `deny_unknown_fields` with `edits: Vec<TextEdit>`. Two shapes
small models emit routinely are hard parse failures:

- a single edit object instead of a one-element array → `invalid type: map,
  expected a sequence`
- `old_text` / `new_text` at the top level with no `edits` key → `missing field
  edits` *and* `unknown field old_text`

The precedent for absorbing this is already in the file: the `absolutePath` /
`oldText` / `newText` aliases exist, per the doc comment at `mod.rs:35`, because
`deny_unknown_fields` turns a camelCase reach into "a hard failure that costs a
full context resend to recover from." These two shapes cost the same resend.

**Fix.** An untagged one-or-many deserializer for `edits` (accept an object or an
array of objects). Whether to also absorb the top-level `old_text`/`new_text`
shape is a **reviewer decision**: it is a second accepted request schema rather
than a lenient encoding of the same one, and it is arguably a step too far.
Recommendation is to implement one-or-many and leave the top-level shape as a
hard failure, but improve nothing else about it.

**Tests:** single object deserializes to a one-element batch; array still works;
`deny_unknown_fields` still rejects a genuinely unknown field (this must not be
weakened as collateral).

---

### 6. Ranged reads authorize whole-file edits by accident

**Severity: this is a decision, not a bug — but it is currently being made by
omission, and two doc comments assert the opposite of what the code does.**

The trace:

- `fs/read.rs:144` — a ranged read that reached EOF (`include_metadata: true`)
  records `ReadEvidence::RevisionOnly`.
- `context.rs:245`, `resolve_visibility` — correctly computes `visible: false`
  for it. The digest is real; the bytes were never shown.
- `edit/mod.rs:294` — `ledger.previous_read(&target).map(|record| record.digest)`.
  `.visible` is discarded. `Trust::from_ledger(Some(digest))` → `Trust::Known` →
  `Verdict::Trusted`.

So a ranged read authorizes an edit of the whole file today. `visible` is
consulted by `read.rs:163` (to decide whether to re-send content) and ignored at
the site where it carries the most weight.

Two comments now contradict the code and must be corrected either way:

- `trust.rs`, `Trust::Known`: "the session has seen exactly the bytes hashing to
  `digest`." A revision-only record is not that.
- `trust.rs`, `verdict`: `expected_sha256` is "the only route open to a caller
  working from ranged reads, which deliberately never record." Ranged reads with
  `include_metadata` do record.

(`Recovery::ReReadWhole`'s doc is *correct* — it describes ranged reads that
never reach EOF, which genuinely record nothing. Do not "fix" it.)

**Recommendation: keep allowing it, but as a distinct state.**

The case for allowing: anchors are content-addressed, not positional. `old_text`
must match exactly and occur exactly once *in the whole file*, so an anchor
formed inside a window is either correct or rejected as `Absent`/`Ambiguous`;
unseen regions cannot be hit by accident. The digest still pins the revision, so
`Stale` still fires. Forbidding it means "read 4000 lines to change 3," which is
the same round-trip cost items 1–5 exist to reduce.

The case against, stated honestly: the model cannot verify uniqueness from a
window, so it will hit `Ambiguous` more often; and — the one genuinely
undetectable case — `new_text` may contain surrounding context the model inferred
rather than saw. Nothing in this tool can catch that.

**Fix.** Split `Trust::Known` into `Seen { digest }` and `Revision { digest }`;
thread `visible` through `from_ledger`; both reach `Verdict::Trusted` on a digest
match. Behavior is unchanged from today — the difference is that it becomes a
stated decision with a test asserting it, and the rejection path learns which
state it was in, so `Absent`, `PartialAnchor`, and `Ambiguous` can add "this file
was read as a window only; text outside it was never shown to you."

**Scope note:** that message needs the window bounds, which `ReadRecord`
(`context.rs:155`) does not carry — it has `digest`, `lines`, `visible`. Adding
`window: Option<(usize, usize)>` touches `read.rs`, `write.rs`, and
`context.rs`'s tests. **Reviewer decision:** include the window bounds, or ship
the trust split with a bounds-free message ("this file was read as a window
only") and defer the line numbers. Recommendation is to defer — the trust split
is the part that must not stay accidental.

**Tests** (`trust.rs` unit tests are pure and cheap):
- `from_ledger` with `visible: false` → `Revision`, with `visible: true` → `Seen`.
- Both reach `Trusted` on a digest match and `Stale` on a mismatch.
- End-to-end in `edit/mod.rs::tests`: ranged `include_metadata` read, then an
  edit, succeeds — and asserts *why*, so a future change that flips this to a
  refusal fails loudly instead of silently.

---

## Rejected for now

> **Partly superseded.** `replace_all` was rejected in the first pass and
> shipped in it. Whitespace auto-apply shipped in the second pass and was then
> **reverted** — so the entry below stands again, and its stated hazard is
> exactly the reason: the model wrote `new_text` believing a different
> indentation. The "safe version" it sketches was built and is not enough on its
> own; applying it needs a contract saying when the rewrite preserves meaning,
> and that contract was never written.

- **Auto-applying whitespace drift.** The tool knows the exact span, so applying
  is tempting. But the model wrote `new_text` believing a different indentation,
  so applying it verbatim silently produces mis-indented code. A safe version
  (detect a *uniform* leading-indent delta, reindent `new_text` by it, reject
  anything non-uniform) is defensible but is materially more machinery than
  everything above. Not in this pass.
- **`replace_all` per hunk.** Genuinely the largest ergonomic win for renames —
  six unique anchors is the thing small models are worst at. Deferred because it
  is not a diagnostics change: a replace-all hunk resolves to N spans, which
  changes the overlap check (`mod.rs:376`), the capacity arithmetic
  (`mod.rs:400`), and the `replacement_count` in the report. It deserves its own
  plan.
- **Line-number addressing / an `nth` occurrence selector.** Easier for small
  models to produce, but it is a second addressing scheme that goes stale the
  moment an earlier hunk in the same batch shifts the file. Revisit only with
  evidence from real failure logs that `Ambiguous` is a common terminal state.

## Gates

Per AGENTS.md. This work is engine-only and touches no UI, so the repaint sweep
and tmux gates are not implicated — but the workspace run is, because of the
`serde_json` feature-unification trap and item 5's deserializer change.

```
cargo test -p pluto-engine
cargo test --workspace
cargo clippy -p pluto-engine --all-targets -- -D warnings
cargo fmt --check
```

**Profiling gate:** state explicitly in the handoff that
`pluto-cli/src/ui/profile.rs`, `bench.rs`, and `pluto-cli/benches/` were
inspected and need no change — no UI state transition, render state, input path,
or interactive hot path is touched. Diagnostic construction is on the *rejection*
path, which is not hot.

**Mock end-to-end:** consider one scenario in
`pluto-cli/tests/mock_headless.rs` for item 2 — a scripted model emitting a
batch with one stale anchor, asserting the event log shows a single retry that
re-sends the batch rather than a multi-call rediscovery loop. This is the
property the item exists for and it is not observable in a unit test. Reviewer
decision on whether it is worth the scenario.

## Open questions for the reviewer

1. Item 4: partial-anchor probe before or after whitespace drift? (Recommend
   after.)
2. Item 5: absorb the top-level `old_text`/`new_text` shape, or only one-or-many?
   (Recommend one-or-many only.)
3. Item 6: is allowing edits from a revision-only read the right call at all, or
   should it require `expected_sha256`? The strict option is cheap in principle —
   the ranged read returns the digest for the model to echo back — but the
   failure mode is a hard refusal, which is the worst thing to hand a weak model.
4. Item 6: carry window bounds on `ReadRecord` now, or defer? (Recommend defer.)
5. Is the mock-headless scenario for item 2 worth its cost?
