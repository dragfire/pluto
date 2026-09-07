# Screen decomposition and comment debt — handoff

## Status

**Shipped** on `ref/review_1`. Two workstreams left over from the September
2026 review of `pluto-cli`, `pluto-tui` and `pluto-engine`. Six findings came
out of that review; four shipped in `cbb0fa1`, two gate bugs in `184aafa` and
`b130346`, and the two below were deferred as follow-up rather than merge
blockers. This plan was written after those gate fixes and landed alongside the
work it describes, which is why it lists them as already done.

Everything below happened. Steps 1a-1f are complete (`a220909`, `0678b84`,
`eef374c`, `1101b82`, `b14085e`, `7e9140b`), workstream 2's rule change is
`f7fd955`, and workstream 3's repair is `b9035de`. The encapsulation invariant
held throughout: `Screen` has no `pub` fields, and `queued_agent` and
`reasoning_effort` went further than required — they are now private behind
`Selection` rather than `pub(crate)`. No golden moved.

**What the decomposition did not achieve.** The plan's landing point was "about
40-50 methods of genuine cross-cutting coordination rather than 150". State
moved but surface did not:

| Measure | `b130346` | `7e9140b` |
| --- | --- | --- |
| `Screen` fields | 37 | 17 |
| `impl Screen` production methods | 150 | 150 |
| `screen.rs` lines | 5313 | 4974 |

Every extracted method gained a 1:1 delegator on `Screen`, some with two hops
(`palette_up_with_registry` → `palette_step` → `self.palette.step`). `Screen`
is a pass-through layer *over* the sub-states rather than a thinner
coordinator, and step 1d's `_with_registry` doubling did not retire — the ten
pairs still exist, with the bare forms in `ScreenTestExt`. That is not a
divergence risk today, because each `ScreenTestExt` method is a one-line
delegation to its twin, but it is the precondition step 1d needed: the tests
still drive `Screen` rather than the extracted states.

Bringing the method count down is follow-on work and needs the callers to reach
the sub-states directly — `pluto-cli/src/ui/components/status.rs` and
`pluto-cli/src/ui/command/dispatch.rs` are the two to start with.

Measurements in the body below were taken at `b130346` and the extraction has
invalidated them. Re-derive with the commands given rather than trusting the
numbers.

## What already shipped, so it is not re-attempted

From the same review, in `cbb0fa1`:

- `AgentRunner::run_loop` went from 901 lines to 70. `AgentPhase<P>` is now
  generic over its pending payload, so `AgentState = AgentPhase<HashSet<ToolCallId>>`
  is the persisted projection and `TurnState.phase: AgentPhase<ToolTasks>` is
  the live state that owns the task handles. The hand-synced mirror is gone.
- The provider registry and its spec resolver share one `RwLock<Arc<ProviderSnapshot>>`,
  so a reload cannot be observed half-applied.
- `translate_key` moved to `pluto-tui/src/input.rs`, returns `Option<Key>`, and
  matches `KeyCode` exhaustively.
- `Screen`'s `pub` fields became private. **This is the half of the encapsulation
  finding that is done**; the size half is workstream 1 below.

## Workstream 1 — `Screen` is a 150-method god object

`pluto-cli/src/ui/screen.rs` holds 3273 production lines, 37 fields, and 150
production methods in a single `impl Screen` block, plus 12 `#[cfg(test)]`
methods. Re-measure with:

```sh
awk '/^impl Screen \{/{i=1} i && /^\}$/{i=0}
     i && /^    #\[cfg\(test\)\]/{g=1; next}
     i && /^    (pub |pub\(crate\) )?fn /{ if(g){t++; g=0} else {p++} }
     END{print p" production, "t" test-only"}' pluto-cli/src/ui/screen.rs
```

The structure is better than that count suggests: the payload types mostly
already exist (`PaletteState`, `StatusLineConfig`, `ModelChoice`, `AgentChoice`,
`TaskListState`). `Screen` is a facade in front of them. This is mechanical
moving, not design work.

### The invariant that must survive every step

**No extraction may reintroduce a `pub` field on `Screen` or on any state it
delegates to.** Private fields with `new()` constructors, per the Rust
conventions in `AGENTS.md`; `pub` fields only on plain data-transfer objects.
That property was just won and is the easiest thing to lose while moving state
between types. Check it after each step:

```sh
sed -n '/^pub struct Screen/,/^}/p' pluto-cli/src/ui/screen.rs | grep -cE '^\s*pub [a-z_]+: '
```

Expect `0`. Three `pub(crate)` fields (`queued_agent`, `reasoning_effort`,
`auto_approve`) are deliberate and may stay.

### Step 1a — move the test-only surface out first

Twelve methods exist only for test ergonomics. Eight build a `test_registry()`
and delegate to a `_with_registry` twin (`push_char`, `pop_char`, `set_input`,
`palette_candidates`, `palette_up`, `palette_down`, `palette_enter`,
`palette_left`); four are private-field accessors (`set_output_tokens`,
`set_context_tokens`, `transcript_mut`, `pending_model_switch`).

Move them to a `ScreenTestExt` trait in a new `pluto-cli/src/ui/screen/test_api.rs`,
declared beside the existing `mod agent;` (screen.rs:44).

**It must be a child module of `ui::screen`, not `ui::test_utils`.** The four
accessors have bodies that touch private fields (`&mut self.transcript`,
`self.output_tokens = tokens`). Rust privacy extends to a module's descendants
only, and `ui::test_utils` is a *sibling* of `ui::screen` — those bodies will
not compile there. `screen/test_api.rs` sees everything `impl Screen` sees.

Churn is per test module, not per call site: each gains one
`use super::test_api::ScreenTestExt;`. Roughly 8-12 added lines against 196 call
sites. `set_input` (111 sites) and `transcript_mut` (61) dominate; the other ten
are 0-9 each. **`palette_left` has zero call sites — delete it rather than
moving it.**

Expect roughly half of this to be deleted again by steps 1b-1f as the tests
learn to drive the extracted sub-states directly. That is not wasted work; it
separates real surface from test scaffolding while the rest of the work happens.

### Steps 1b-1f — extract the clusters, smallest first

The fields group cleanly. Do them in this order; 1b and 1c are small enough to
prove the shape and the coverage in one sitting.

| Step | Cluster | Fields | ~Methods | Existing type |
| --- | --- | --- | --- | --- |
| 1b | Token meter | `context_tokens`, `input_tokens`, `output_tokens`, `context_limit` | 6 | new newtype |
| 1c | Statusline | `statusline`, `statusline_draft`, `layout` | 9 | `StatusLineConfig` |
| 1d | Palette | `palette`, `command_error` | ~24 | `PaletteState` |
| 1e | Composer | `input`, `pending_steers`, `steer_notice`, `restored_steer_prefix_bytes`, `prompt_block`, `prompt_history` | ~17 | new |
| 1f | Selection | `model`, `agent`, `model_choices`, `agent_choices`, `pending_model_switch`, `pending_agent_switch`, `queued_agent`, `queued_agent_persist`, `reasoning_effort`, `model_updated_tick`, `provider_choices` | ~13 | `ModelChoice`, `AgentChoice` |

**Palette (1d) is the highest-value single step**: ~24 of 150 methods over 2
fields, and every one of them already takes `&CommandRegistry` as a parameter.
They are registry-injected already, so they move onto `PaletteState` without
changing any call site's data flow. It also retires the `_with_registry`
doubling — ten pairs exist solely so the bare form can be a test convenience,
and once the state owns its own methods the tests construct it directly.

Locate the current members with:

```sh
grep -n '    \(pub \)\?\(pub(crate) \)\?fn [a-z_]*palette' pluto-cli/src/ui/screen.rs
grep -n '    \(pub \)\?\(pub(crate) \)\?fn .*command_error' pluto-cli/src/ui/screen.rs
```

### Where this lands

`Screen` becomes a composition root holding roughly six sub-states, with the
reducer dispatching into them — about 40-50 methods of genuine cross-cutting
coordination rather than 150. Do not chase a line count below that; the
remaining methods are the ones that legitimately span clusters.

### Coverage, and why this ordering is safe

The render path is well guarded: the `ui::repaint_invariants` sweep, the insta
goldens under `pluto-cli/src/ui/snapshots/`, and the named seeds in
`ui::regression_seeds` all exercise it. Run the heavy sweep **per extraction**,
not once at the end:

```sh
PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants
```

A failure writes `pluto-cli/proptest-regressions/ui/mod.txt`. Delete it if it
came from a deliberate mutation; commit it if it caught something real, and add
a named seed to `ui::regression_seeds` per `pluto-cli/AGENTS.md`.

## Workstream 2 — comment archaeology

49 comment lines in production code narrate the incident that motivated the code
rather than the constraint the code must satisfy. Markers are phrases like "used
to", "which is how", "is exactly how", "cost a debugging cycle". Count them with:

```sh
for f in $(find pluto-engine/src pluto-cli/src pluto-tui/src -name '*.rs' \
   ! -name 'regression_seeds.rs' ! -name 'edit_invariants.rs' ! -name 'model_invariants.rs' \
   ! -name 'repaint_invariants.rs' ! -name 'test_utils.rs' ! -name 'bench.rs' ! -path '*view/tests.rs'); do
  tl=$(grep -n '^\(pub(crate) \)\?mod tests\|^mod tests' "$f"|head -1|cut -d: -f1); tl=${tl:-999999}
  n=$(awk -v t="$tl" 'NR<t && /\/\/.*(used to |it used to |was how|cost a debugging|before it became|which is how|is exactly how|is what made|once named|shipped during|is how this surfaced)/' "$f"|wc -l)
  [ "$n" -gt 0 ] && echo "$n $f"
done | sort -rn
```

The excluded names are modules gated `#[cfg(test)]` at their *declaration* site
(in `ui/mod.rs` and `tools/fs/mod.rs`) rather than inside the file, so a
per-file scan counts them as production code and inflates the total to 64.
Comments in those files are test documentation and out of scope.

Comment ratio in `pluto-engine` production code is 23%; `pluto-cli` 17%;
`pluto-tui` 15%.

### Do the rule change first — it is the only part that prevents recurrence

`AGENTS.md`'s Comments section currently says:

> Comments that record an invariant, a trap, or a rejected alternative earn
> their place.

"A trap" reads as an invitation to write the incident, and nothing there
distinguishes *the constraint* from *the story of discovering it*. The
archaeology accumulates because authors are following the rule as written. Add a
third bullet to that section, something close to:

> State the constraint, not the incident. "The newlines are unconditional
> because the caret parks inside the composer" earns its place; "the mock runs
> are how this surfaced" does not — that belongs in the commit or the PR. If the
> comment goes stale once the bug is forgotten, it is history, not an invariant.

Ten minutes, and it shapes what gets written from here on. The cleanup below
decays; this does not.

### Then two passes, and explicitly not a sweep

**Do not bulk-edit comments.** The one pass that has already happened lost a
load-bearing rationale — see the repair in workstream 3 — because the editor did
not have that code paged in. The failure mode of a comment sweep is deleting
exactly the comments worth keeping. Distribution supports the same conclusion:
49 markers across 31 files, most holding one or two.

1. **Deliberate pass**, worth paging in — the five files holding 20 of the 49:
   `pluto-engine/src/providers/mod.rs` (5), `pluto-engine/src/config.rs` (5),
   `pluto-cli/src/ui/toolview.rs` (4), `pluto-cli/src/ui/transcript.rs` (3),
   `pluto-cli/src/ui/components/transcript/render.rs` (3).
2. **Opportunistic** — the remaining 29 markers, spread over 26 files, get
   cleaned when their file is opened for another reason.

The reference for the right cut is already in the tree. In `cbb0fa1`,
`spawn_catalog_refresh` in `pluto-cli/src/runtime/bootstrap.rs` went from a
28-line doc comment to four, keeping the three constraints (the running catalog
and provider registry must stay paired, `RuntimeSession` owns the handle and
cancels it on quit, atomic replacement survives cancellation) and dropping the
narrative. `pluto-engine/src/agent/protocol.rs` and `agent/budget.rs` were cut
the same way. That judgment was right; only its coverage was narrow.

**Do not add a lint for this.** Grepping comments for "used to" fights
legitimate uses and produces the kind of gate people bypass.

## Workstream 3 — one repair, do it with either workstream

`pluto-cli/src/runtime/event_loop.rs:520` reads:

```rust
// Always printed, hint or none — see `exit_epilogue`. Ends in a newline, so
```

`exit_epilogue` (same file, line 545) has no doc comment, so the cross-reference
now points at a function that explains nothing. The rationale it used to carry:
the caret parks *inside* the composer, several rows above the bottom of the
frame, so a process that exits where it stands hands the shell a cursor mid-row —
zsh marks the unterminated line with a reverse-video `%` and starts its prompt on
the composer's bottom border, which makes the border look like it was never
drawn. That is why the newlines are unconditional.

The behavior is pinned by a test (`assert_eq!(bare, "\n\n\n")`), so this is not a
live defect — but the test says *what*, not *why*, and the next editor to see
three seemingly arbitrary newlines has nothing to stop them making it
conditional. Either restore that sentence on `exit_epilogue` or drop the
cross-reference. Restoring is better.

## Gates

Both workstreams are `pluto-cli`-heavy, so `pluto-cli/AGENTS.md` governs. The
short version:

```sh
cargo xtask fast                      # pre-commit; fmt, clippy, fast suites
cargo xtask full                      # before landing
PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants
cargo insta review                    # if a golden moves
```

`cargo xtask fast` is the pre-commit hook (`core.hooksPath`), so it runs whether
or not it is invoked by hand.

Workstream 1 changes no behavior, so **a moved golden is a defect, not an
update**. Do not `cargo insta accept` a snapshot diff during an extraction
without explaining what legitimately changed.

Workstream 2 changes no code at all. If any gate reacts to it, something other
than a comment was edited.

## Framing for whoever picks this up

These are the two findings that were *not* merge blockers, and they should not
be treated as urgent. Neither is a correctness problem: `Screen` is large but
encapsulated and well tested, and the comments are over-explanatory rather than
wrong. The cost they impose is on reading speed and on the next person's
confidence about where state lives.

The ordering above is deliberate. Workstream 1 is sequenced smallest-first so
the coverage story is proven on a cheap step before the expensive one, and
workstream 2's rule change comes before its cleanup because the cleanup without
the rule just refills over the following months.

The one thing to resist in both: a large mechanical pass that looks like
progress. In workstream 1 that is extracting all five clusters in one commit,
which makes a golden regression impossible to bisect. In workstream 2 it is the
comment sweep, which has already cost one real rationale.

## Related

- `docs/ARCHITECTURE.md` — current behavior; updated in `cbb0fa1` for the
  `TurnState`/`AgentPhase<P>` split and the provider snapshot.
- `pluto-cli/AGENTS.md` — the UI test gate, the sweep, and the golden rules.
- `AGENTS.md` — Rust conventions, the Comments section this plan proposes
  amending, and the "verify the test can fail" rule.
- `docs/plans/ARCHITECTURE_CODE_QUALITY_REVIEW.md` — an earlier, separate review;
  its findings are not these.
