# Terminal rendering: make the oracle trustworthy and the invariants total

> Phase numbers in this repository's rendering work refer to this document.
> `RENDER_COORDINATION_STATE_MACHINE.md` is a separate, still-unimplemented
> plan; it says so in its own status block, and nothing here completes it.

## Blocker: Phase 2 is written and red

Branch `wip/transcript-preservation-property` carries Phase 2's ordered
preservation property, the seeds that reproduce it, and the driver tests below.
It does not pass, and it is not on `polish_round_1` for that reason. The
property is correct and the renderer is not; do not weaken it to land it.

It has found four transcript-loss defects that every existing gate misses. Two
are fixed on that branch:

| Defect | State |
| --- | --- |
| Pending cement skipped when the live block fills the viewport — the append was emitted only when rows remained above the block, while the watermark advanced regardless | Fixed, `bank_rows` scrolls it into native history |
| The same flush banked one blank row per viewport row | Fixed by writing a screenful at a time and scrolling out exactly what was written |
| Covered cement dropped when the live block grew under an overlay — the restore had no rows to redraw into, and the eviction exemption meant it was never banked | Fixed; `Coverage` now records the cement count at coverage so rows already in native scrollback are distinguished from rows cemented while covered |
| A live row reached native scrollback | Fixed. `bank_rows` wrote each row over the cells the previous frame left, so a cement row shorter than the one beneath it carried that row's tail and the pair was banked as one line. Not `stale_rows_below`, which was the wrong first guess. Guarded by `banking_a_short_cement_row_does_not_carry_the_row_beneath_it`. |
| **The restore redraws rows already in native scrollback** (seed `0b2b8ca1…`, width 40, height 29: `✗ FAULTED` twice) | **Open, and not a restoration tweak.** Surfaced in review by the oracle as it stood once the stale-tail defect was corrected; the shared-occurrence change below did not find it and addresses a separate weakness. |

### Eviction accounting: what the counter indexes

`BankedHistory` carries two facts, because resetting a count at a purge is only
one of them:

- `rows` — an offset into *the sequence native scrollback actually holds*.
- `canonical_prefix` — whether that sequence is a prefix of the canonical
  transcript, so the offset means anything to a frame carrying canonical rows.

Ordinary appends preserve the prefix; a bounded replay destroys it.
`render_history_tail` keeps the root header and truncates the middle, so what
the terminal holds is neither a prefix nor a suffix of the canonical rows and no
offset into it is meaningful. `canonical_offset()` returns `None` there, and a
consumer that cannot index must reconstruct rather than restore.

The count follows *evictions*, not calls to the flush: ordinary scrolling
through the band above the live block is how most rows reach history, and a
purge resets both fields. `assert_banked_matches_scrollback` checks the count
against the terminal rather than against the call sites, which is what makes it
a count and not another proxy. The test oracle stays independent of all of this.

### Open: the eviction count is not a count

`evicted(scrolled.len())` counts rows *written into the band*, not rows scrolled
out of it. The two coincide only when the band is already full of transcript,
which is why it looked right in the fixtures that had one. Five reproductions
contributed in review are `driver::tests` now, named for the contract rather
than the review; three fail:

| Probe | What it shows |
| --- | --- |
| `startup_floor_blanks_are_not_counted_as_transcript_rows` | A shell floor of 2 makes the first append evict two *blank* rows. They are counted as transcript, so the restore skips two real rows. This is lost content, not a misplaced anchor. |
| `live_growth_evictions_are_counted` | The shrink repair scrolls the band without counting. Growing the live block leaves two cement rows in history against a count of zero, and a later overlay close redraws them: `c01, c02, c01, c02`. |
| `growth_then_overlay_close_keeps_each_cement_row_once` | The consequence of the above at the close. |

The model this needs is **placement**, not populations. Two counts do not
determine which rows leave: for a band of

    [blank, blank, c01, c02, c03]

scrolling twice evicts zero transcript rows, because evictions come off the top
of the region and the shell-floor blanks are there. `min(scrolled, displayed)`
predicts two. Verified against `VirtualTerminal`.

So the state has to say *where* the displayed transcript starts, not only how
much of it there is — the row the driver already computes as `history_top`.
Each scroll of `n` rows over a region then evicts
`min(n.saturating_sub(history_top), displayed)` transcript rows, and the rest
are rows above it that were never transcript.

A transcript row is in exactly one of three states, and the third is easy to
forget:

- **banked** — in native scrollback,
- **displayed** — on screen above the live block,
- **covered** — neither, because an overlay is over it. The eviction exemption
  is what creates this state, and it is the reason a covered row cannot be
  counted as either.

The invariant is that the three partition the rows placed so far. Every
scrolling site — the append band, the shrink repair, the flush, the purge —
moves rows between them, and none may lose one.

`driver::tests::transition_*` drive one change each and assert exact history
and exact screen on both sides, plus the count the driver holds. Expectations
are stated as literals, not carried over from a previous capture: comparing
output with output passes whenever both are wrong the same way.

Seven transitions are covered — append past the band, live growth, overlay open,
overlay close, a nonzero startup floor, cement arriving under a filling overlay,
and reconstruction. Five pass, including the two the partition was least
exercised on: cement that arrives while covered survives its close, and a
reconstruction counts against the replay rather than carrying a count forward.

The two that fail are bookkeeping, and the tests say so by asserting the
rendering separately:

| Transition | Terminal | Count |
| --- | --- | --- |
| Live growth | `["c01","c02"]` banked, `["c03","c04","a","b","c","d"]` shown — correct | 0, expected 2. The shrink repair evicts the right rows and records none. |
| Startup floor | two shell rows scrolled out, all five transcript rows on screen — correct | 2, expected 0. Blank shell rows counted as transcript, so the restore would skip two real rows. |

Together these are the placement model's two halves: `+= n` over-counts when
rows above the transcript absorb the scroll, and under-counts when a site
scrolls without recording. Neither is a rendering defect.

### Implementation attempts, reverted

Four shapes were tried against the transition tests in one sitting. All four
failed and the tree is back at the committed baseline. What follows is what
each did, not what it settled — the architecture was being chosen by which
formula left fewer tests red, which is not a reason.

| Shape | Outcome |
| --- | --- |
| Per-site accumulation (`scrolled`/`placed`) | Four failures. "One row written, one transcript row evicted" does not describe the append band, which interleaves writes and scrolls. That refutes the rule, not accumulation: an accounting that tracks what each operation actually evicts is untried. |
| Derived, `banked = transcript - min(transcript, live_top)` | Two failures, both overlay exemption. Recomputing avoids accumulator drift but can be wrong every time instead; passing six transitions says nothing about the seventh. **Remains a candidate.** |
| Same, guarded on `area.y == 0` | Two failures, a different two. |
| Explicit `covered_rows` from the exempted shrink | Three failures, one of them previously green. A term added to repair a geometry formula only moves the uncertainty from `banked` into `covered`; it has to carry independently maintained information about rows. |

The partition

    placed = banked + displayed + covered

is an invariant worth holding, not an algorithm. It also needs its row sequence
defined across bounded reconstruction, where `placed` is not a prefix of the
canonical transcript.

### Why no count can work, and the ranges that can

The candidate's refutation is not that it computes the wrong number. It claims
the wrong *rows*. In the preserved sequence the overlay covers `c04`-`c05` — the
tail — while `c01`-`c03` stay displayed; the count claims a banked prefix of
`c01`-`c02`. Closing then restores from a different end than the one that was
covered. A scalar can only ever name a prefix, so this rules out the
geometry-only family rather than one formula in it.

Covering and scrolling are different operations on the same sequence, and the
state has to distinguish them:

- covering removes rows from *display* without banking them, off the tail;
- scrolling banks the particular rows evicted, off the head.

Both are expressible as an ordered partition of transcript row indices, which
needs two boundaries rather than a count:

    [ 0 .. b )        banked      leaves the front, by scrolling
    [ b .. d )        displayed   on screen above the live block
    [ d .. placed )   covered     hidden by an overlay

`b` rises when a scroll evicts; `d` falls when an overlay covers. Rows evicted
by a scroll of `n` over a band of height `h` are
`n.saturating_sub(h - (d - b)).min(d - b)`, which is where the rows above the
transcript — a startup floor's, for instance — stop being counted as transcript.

Hand-checked against the traced sequence and all seven transitions; it agrees
with every one. That is pen-and-paper agreement, not a passing test, and the
last four shapes each agreed with the cases their author thought of. It is the
next candidate to implement and refute, not a conclusion.

Its row sequence still needs defining across bounded reconstruction, where
`placed` is not a prefix of the canonical transcript.

The next attempt should keep one candidate and its smallest failing sequence,
trace row identities through each write, scroll, cover and purge, and find the
first divergence from the terminal — then decide between maintaining placement
directly and deriving counts from it. `wip/accounting-candidate-derived` carries
the derived candidate so its failures can be inspected rather than taken from
this note.

Fixed in this pass, from the same review:

- An unknown offset reconstructs instead of restoring. `canonical_offset()`
  returning `None` was being read through `unwrap_or_default()`, so "unknown"
  became "nothing banked" and a bounded replay was redrawn under itself.
- Replay provenance comes from the caller (`ReplayScope`). The driver compared
  `history.len()` with the frame's cement count, which through
  `render_reflow_with_emission` compares an already-truncated frame with itself
  and always matches. The runtime knows whether it truncated; nothing else can.

### What the property does and does not prove

Cement and the expected visible live rows are matched against one pool of
observed occurrences, each consumed once, so a live row cannot discharge a
cement row's obligation. An overflowing live block is clipped from the top and
still shows its tail, so the expectation is its last `height` rows — treating it
as showing nothing rejected a legitimate rendering, which `oracle_tests` now
pins in both directions.

It drops blank rows on both sides, so it does not establish blank-row
preservation, and order is checked over cement only.

Next: the accounting above, then land Phase 2, then Phase 3 (cheap once its
comparison helper exists), then Phase 1, the rest of Phase 4, and Phase 6.

## Status

Open. Proposed on 2026-09-19 after four rendering defects were fixed on
`polish_round_1`:

| Commit | Defect |
| --- | --- |
| `0224c1b` | `render_full` erased the whole display; tmux banked the screen into scrollback, duplicating the live block once per repaint |
| `0acba18` | A thought receipt carried no text, so `ctrl+o` could not reveal reasoning that preceded the first tool call |
| `3829d89` | Three of five cement boundaries never closed the compact reasoning window |
| `387b67c` | A palette open evicted the transcript it only covers; closing it redrew those rows, duplicating the session header once per cycle |

Two of the four (`0224c1b`, `387b67c`) were invisible to every gate in the
repository. This plan is about why, and what would have to be true for the next
one to fail a test instead of reaching a user.

Revised after reviewing the current renderer and test harness. The contracts
below distinguish temporary coverage from loss, and restoration from resize
reconstruction. No phase is implemented by this document update.

### Phase 5 audit result (2026-09-19)

The audit ran; none of its three candidates produced a type change worth
making, and it found a defect instead.

| Candidate | Verdict |
| --- | --- |
| `cement_railed` / the `railed` set | No change. Both live inserts sit in the same `if let` as the `calls.push` they guard. The two `replay.rs` pushes correctly skip `railed` — those calls are already terminal and resume never restarts tool execution — but nothing says so; that is a comment, not a type. |
| `plan_scrollback`'s watermark | Made pure. It advanced its `&mut` argument as a side effect of planning, so "emit the append, forget to commit" — which re-appends next frame — was held off by the driver copying into `next_emission` and nothing else. The advance now rides in `ScrollbackPlan::next_emission`: planning cannot move the watermark, and a caller holding rows to emit holds the advance with them. |
| `InlineViewport`'s `cement_rows` | No change. Moving the covered-row record into the type was tried and reverted; the record stays on the driver, where the fix below re-keys when it is taken. |

**Defects found and fixed.** Three, all on the resize-under-overlay path.

1. *The replay wrote nothing.* `render_explicit` emits replayed history only
   `if area.y > 0`; an overlay filling the viewport puts `area.y == 0`, so a
   reflow purged native scrollback and then restored none of it. Both reflow
   entry points now defer while the overlay fills the viewport.
2. *The deferred reflow resumed under the wrong replay policy.* The runtime
   prepares bounded history that keeps the root header outside the row cap
   (`render_history_tail`). Letting `pending_resize` resume the reflow inside
   the driver substituted a plain suffix of the frame's cement, dropping that
   header. `render_reflow_with_emission` now returns `ReflowOutcome` and the
   event loop reissues the reflow instead.
3. *The covered placement was never re-established.* Filtering a palette
   shrinks it below the viewport, so the deferred reconstruction runs while the
   overlay is still open and moves the block. `render_explicit` now re-records
   the placement when a purge leaves an overlay up. Keying the record on the
   overlay *filling* the viewport instead was tried and is wrong: filtering
   moves the placement without reconstructing anything, so a regrown palette
   recorded the filtered block's anchor and duplicated a row.
4. *The deferral retried on a timer.* Every deferred attempt rescheduled 75 ms
   later and re-formatted the bounded history before the driver could find the
   overlay still covering, for as long as the palette stayed open. The reflow
   state now disarms on a block and re-arms on the first frame that uncovers
   the transcript.
5. *Two owners for the deferred reconstruction.* `observe_resize` arms the
   driver's own `pending_resize`; deferring left it armed. Disarming the
   runtime timer then lifted the loop's suppression of ordinary updates
   (`LoopTimer::None if ... !resize_pending()`), so the closing update reached
   the driver and promoted itself into the driver's reflow — purging and
   replaying a plain suffix, dropping the header, before the caller's
   reconstruction repaired it. A deferral now surrenders `pending_resize`, so
   the caller is the only owner.

Guarded by seven driver tests over the terminal model, including one that
drives the resize notification and asserts a header kept outside a two-row cap
survives the close, and two reflow-state tests for the timer coordination. The tmux test at 80x14 → 80x18 is end-to-end
smoke coverage of the final-state contract — real key routing, a real SIGWINCH,
the emulator's own scrollback. It is **not** a regression guard for the
deferral: against a reintroduced defect it fails in roughly half of isolated
runs and passes under parallel load, because the follow-up size recheck often
repaints correctly before the pane settles. That intermittency is itself a
finding — the terminal-level symptom is not deterministic.

This is Phase 4 work (resize is reconstruction), reached from the Phase 5
audit. Phases 1–3 and the rest of 4 are untouched.

## What actually went wrong

### The oracle was inverted

`pluto-cli/AGENTS.md` already names three gates written specifically for the
class `0224c1b` belongs to: `overtall_unsplittable_stream_leaks_no_live_rows_into_scrollback`,
`overtall_table_stream_leaks_no_live_rows_into_scrollback`, and the
`repaint_invariants` sweep, which includes "only cement reaches scrollback".
All three **passed against the shipped defect**.

They passed because `VirtualTerminal` modelled `ClearMode::FromCursorDown` as
blanking cells. In tmux an erase covering the entire display moves the visible
rows into scrollback first. Measured, in a 10-row pane:

| Cursor when `CSI J` is issued | tmux `history_size` after |
| --- | --- |
| row 0, column 0 | 10 |
| row 1, column 0 | 0 |
| row 0, column 3 | 0 |

The model's own doc comment had said for months that it "is used as an oracle
for geometry, so where it disagrees with a real terminal it certifies the wrong
answer". That is exactly what happened: a wrong oracle does not weaken the
tests built on it, it inverts them. Correcting the model (in `0224c1b`) made all
three gates fail against the restored defect without changing one line of them.

### No invariant covered a round trip

`387b67c` was introduced on 2026-08-25 by `2ba66f5 fix(ui): restore transcript
after palette close`, which fixed the opposite symptom — before it, closing a
palette left a blank band where the transcript had been. Its fix redrew the
canonical rows without stopping them being evicted on the way up, trading
"transcript vanishes" for "transcript duplicates". It shipped on master for
three and a half weeks.

Measured at 107x14, three open/close cycles at `8d645e4`: four copies of the
session header, `history_size` 12. The repository had a test for "is the
transcript back?" and none for "is it back *once*?".

### Replacing the model with a library would not have helped

Checked against the two behaviours the renderer depends on:

| | Scroll with `DECSTBM` top = 0 | `CSI J` at the home cell |
| --- | --- | --- |
| tmux (measured) | pushes to history | pushes the whole screen to history |
| `VirtualTerminal` before `0224c1b` | pushes when `top == 0` — correct | blanked cells — **the defect** |
| `vt100` 0.16.2 | `grid::scroll_up` pushes only `if !scroll_region_active()` | `erase_all_forward` blanks cells |
| `alacritty_terminal` 0.26.0 | `grid::scroll_up` pushes `if region.start == 0` | `ClearMode::Below` blanks cells; only `ClearMode::All` pushes |

Two conclusions, both load-bearing for the phases below.

First, the hand-rolled model already agreed with Alacritty on the rule the whole
cement design rests on, and `vt100` — a current dev-dependency — does not: under
`vt100` the scroll-region eviction would appear to push nothing into history at
all. Adopting it as the oracle would have introduced a worse blind spot than the
one it removed.

Second, every candidate shares the `CSI J` blind spot. That is not an accident.
Scrollback-on-erase is undocumented emulator policy, not ECMA-48 — Ghostty's ED
reference discusses scrollback only for mode 3, and xterm.js carries a standing
issue titled "Atypical Erase In Display behaviour" observing that
implementations vary. There is no specification to be correct against, so no
library can be correct on our behalf. The authority is the terminal we ship
into.

## What is already guaranteed

Landed in the four commits above, and not to be re-litigated by this plan:

- `VirtualTerminal` models the home-cell display erase as a scrollback move, and
  says in its comment that only tmux was measured.
- `ClearMode::FromCursorDown` has no production caller; its doc names the trap.
- `render_full` erases row by row, and the driver test
  `a_full_viewport_relative_repaint_leaks_no_rows_into_scrollback` fails without it.
- A full-height volatile overlay no longer evicts the rows it covers, and the
  restore returns the live block to the row the overlay found it on.
  `an_overlay_open_and_close_duplicates_no_transcript_row` fails on either half
  reverted alone.
- `opening_and_closing_a_palette_does_not_duplicate_the_transcript` asserts the
  same contract in tmux, at 110x14.
- `palette_profile_covers_full_height_open_and_close` asserts `line_breaks == 0`:
  covering the transcript and giving it back must not scroll the terminal once.

## Contracts and test boundaries

Define these contracts before implementing the assertions:

- **Ordinary rendering at a fixed size:** the application-owned transcript in
  history followed by the visible screen preserves canonical cement content,
  order, and expected multiplicity. Two legitimate rows with identical text
  must remain two occurrences. Volatile rows must not leak into history.
- **While a full-height overlay is open:** covered cement may be absent from
  both history and screen. Opening and repainting the overlay must preserve
  existing history and must not bank copies of the covered rows. This contract
  assumes no concurrent transcript updates; updates during coverage need an
  explicit scenario with an updated expected transcript.
- **After that overlay closes:** the complete transcript must be present again
  with its expected order and multiplicity. For a quiescent open/close cycle,
  restore the prior placement and cursor as well as screen content and history.
- **After resize reconstruction:** preserve the transcript retained by the
  runtime's replay policy, in order and without extra occurrences, rendered at
  the final width. Specify the replay limit, wrapping, and final placement in
  each scenario. Physical history size and its split from the visible screen
  need not equal the pre-resize snapshot.

The expected transcript must be derived independently of the emission planner
and of what the backend happened to emit. The existing sweep's set of normalized
strings cannot express this contract: it discards multiplicity, and `norm()`
removes all whitespace. Build an ordered expectation that preserves meaningful
spacing and repeated rows, with only explicitly justified terminal-padding
normalization. Isolate application output from shell content and blank pane
padding; keep the test history limit above the expected output unless testing
retention itself. Include distinguishable rows to make ordering errors visible
as well as deliberately repeated rows to exercise multiplicity.

These terminal contracts do not prove that the application retained reasoning
before rendering it. `0acba18` needs a separate event-to-expansion assertion that
reasoning preceding a tool call can be revealed. `3829d89` needs assertions at
each cement boundary that the compact reasoning window closes. Comparing a
terminal with a canonical frame cannot detect content missing from both.

The conformance boundary is the framework's existing `Backend` interface:
semantic commands and structured line writes enter the model directly and enter
tmux through the production encoder. Scenario fixtures extend the test harness;
no production provider registry or new terminal abstraction is proposed.
Failures must distinguish model/encoding divergence, transcript loss or extra
occurrences, placement errors, and unsupported or unavailable measurement.

## Phases

Implement the contract definitions above, then Phase 1's focused conformance
gate, Phase 2's preservation assertions and mutation checks, and Phase 3's
boundary-sized end-to-end scenarios. Phase 4 builds on those helpers but uses
operation-specific contracts. Phase 5 is independently shippable; Phase 6 is a
timeboxed investigation. Estimates cover harness work and verification, not an
unbounded allowance for defects the new tests discover.

### Phase 1 — Pin the model to tmux with a conformance gate

The model keeps its job as the fast in-memory backend: the `repaint_invariants`
sweep runs 1024 cases and cannot spawn tmux. What it loses is the authority to
decide what a terminal does. It becomes a cache of tmux's behaviour, kept honest
by a differential test.

Feed the same sequence of `TerminalCommand`s and structured line writes into
`VirtualTerminal` and a `CrosstermBackend` whose encoded output is delivered to
a tmux pane. `VirtualTerminal` consumes semantic operations, not a general ANSI
byte stream; the tmux branch must exercise the production encoder.

Cross the operations with cursor positions the geometry produces (home cell,
top row non-zero column, mid-screen, last row, inside and outside an active
scroll region). Compare visible cell text, history contents and order,
`#{history_size}`, cursor position, and cursor visibility. Equal history counts
alone do not establish equal histories. Styling and synchronized presentation
timing are outside this geometry contract; explicitly record which command
effects can only be checked through their resulting state.

- Harness: extend `pluto-cli/tests/support/mod.rs` with structured state capture
  and a way to deliver the production encoder's bytes without shell echo or
  prompt contamination. Synchronize capture with completion of the sequence;
  a fixed sleep is not evidence that tmux processed the output. Record tmux
  version, dimensions, history limit, and relevant configuration in failures.
- Scope deliberately: the commands the driver emits and the positions the layout
  produces, not a general VT conformance suite. `vttest` and `esctest` exist for
  the latter and test the opposite direction (emulator against spec).
- Coverage floor: every variant of `TerminalCommand`, including each clear
  mode, has at least one measured expectation. Add text writes with ordinary,
  wide, and combining characters, and short sequences that expose persistent
  state: set/reset margins then scroll, erase then write, cursor movement then
  write, and writes near the final column. Fresh panes or validated resets
  must isolate scenarios.
- Exit criteria: the scoped sequence matrix passes, and a deliberately restored
  model defect makes it fail. Diagnostics identify the operation sequence and
  the first differing grid, history, or cursor state. One isolated example per
  enum variant is not sufficient conformance.
- Where it runs: with the other tmux targets, which `cargo xtask fast` already
  excludes for time. CI installs tmux, and the existing availability check
  already hard-fails when `CI` is set.
- Planning allowance: one to two days for delivery, synchronized capture, the
  focused matrix, and mutation verification. Re-estimate after the first
  end-to-end sequence; model divergences are separate findings.

**What it does not buy.** It pins the model to tmux only. iTerm2, Ghostty and
Apple Terminal remain unverified, and the user-visible report that started this
work came from a non-tmux terminal. Phase 6 is the honest follow-up.

### Phase 2 — Add ordered transcript preservation to the sweep

Extend the existing sweep with the fixed-size and overlay contracts above.
Retain the existing checks for append-only history, live fidelity, watermark,
width, and transcript identities; preservation complements them.

The new assertion compares an ordered expected transcript with its occurrences
across history and screen at unobscured checkpoints. During full-height
coverage, assert history preservation instead; after closure, assert complete
restoration. Do not require covered rows to remain physically visible.

This targets extra occurrences (`0224c1b`, `387b67c`) and loss (the
pre-`2ba66f5` blank band). It does not replace the application-level checks for
reasoning retention and settlement described above.

- Reuse the sweep's step, size, and layout generation, but add the ordered
  expectation and explicit open/repaint/close scenarios. Ensure generated
  sequences reach restoration checkpoints instead of relying on incidental
  slash input and cancellation to exercise the whole round trip.
- Include repeated content and meaningful whitespace in fixtures. Do not reuse
  `declared_cement`'s `HashSet` or whitespace-stripping normalization as the
  preservation oracle, or derive expected emission from `plan_scrollback`.
- Verify it can fail against each relevant defect: restore the display erase,
  restore the overlay eviction, restore the faulty restore anchor, and
  reintroduce loss of the visible transcript on close. A property that passes
  against a defect it claims to cover is the failure mode `pluto-cli/AGENTS.md`
  already warns about, and it has bitten here before.
- Draw at least one additional mutation from a loop bound, comparison, or slice
  index in the current code, independently of the known defects. Record which
  assertion each mutation trips and restore the code before the final gates.
- Exit criteria: ordered preservation and coverage/restoration checks pass the
  1024-case sweep, and every claimed regression is caught under mutation.
- Planning allowance: one to two days for the helper, generator changes, and
  mutation verification; newly discovered defects are estimated separately.

### Phase 3 — Run the terminal gate at a size matrix

Both terminal defects were small-pane-only, and the palette one changed shape
between 10, 12 and 14 rows: at 14 the transcript fit and only the eviction
mattered; at 12 rows were already banked and the restore anchor mattered too.
Every tmux test currently pins one size.

- Drive one canned session through real key routing at heights just below, at,
  and above the overlay's full-height threshold. Derive those cases from the
  fixture's actual layout at each chosen width; include a width that wraps the
  transcript. Retain the measured 10-, 12-, and 14-row regression cases.
- Cross those boundaries with transcript that fits on screen and transcript
  already partly in history. Exercise repeated open/repaint/close cycles and
  apply the appropriate Phase 2 contract at each checkpoint.
- For a shorter overlay, assert transcript content, order, and multiplicity;
  do not silently make the known tall-pane placement shift an accepted
  full-height restoration behavior. Keep that placement issue tracked below.
- Keep the existing single-size tests and their content/order assertions.
- Exit criteria: every selected geometry and history-state branch is reached
  through the application, and failure reports identify the size and scenario.
- Planning allowance: half a day to a day once the comparison helper exists.
  Measure the resulting runtime; the four terminal targets were reported at
  about 31 seconds when this plan was proposed.

### Phase 4 — Verify restoration and reconstruction separately

For reversible coverage at a fixed size, capture a settled state, open the
surface, repaint it, close it through the real entry point, and compare content,
history, placement, and cursor against the restoration contract. Keep time and
background events controlled so unrelated changes do not contaminate the
comparison. Cover:

- palette open then close (landed, tmux)
- approval modal open then dismiss, accounting for any semantic effect of the
  dismissal rather than assuming it is a pure visual operation
- task panel expand then collapse, with its placement policy stated explicitly

Resize A -> B -> A is a reconstruction scenario. The runtime calls
`render_reflow_with_emission`, which purges and replays, and limits replay rows.
Specify retained content and final geometry before asserting equality. Test both
below and beyond the configured replay limit and drive the real resize preview
and settled reflow path. `VirtualTerminal::resize` uses clip/pad semantics, so
an in-memory resize test alone cannot certify the real terminal behavior.

For a theme switch and switch back, inspect the runtime path and choose the
restoration or reconstruction contract it implements. Verify restored styles
with an escape-aware capture where needed; Phase 1's text geometry comparison
does not prove style fidelity.

- Exit criteria: each operation has a stated retention and placement contract
  and a test at the boundary where its behavior is observable. Unexpected loss,
  extra occurrences, or movement is a finding, not a reason to weaken the
  expectation to match the implementation.
- Planning allowance: one to two days for scenarios and verification after the
  helpers exist. Triage discovered defects separately; this phase does not
  promise to fix an unknown number of them within that allowance.

### Phase 5 — Convert remaining "every caller must remember" rules into types

`3829d89` is the precedent: making `reasoning_elapsed` a required parameter of
`settle_and_cement` turned a convention into a compile error and immediately
named the three call sites that had forgotten it. Audit for the same shape:

- `cement_railed` / `cement` and the `railed` set — can a caller cement a call
  id that was never railed?
- `plan_scrollback`'s emission watermark — can a frame be rendered without
  advancing it, or advanced twice?
- `InlineViewport`'s `cement_rows` — five methods mutate placement; only
  `layout_from_anchor` is supposed to set `area`.

Not every case is worth a type change; the deliverable is a short list of which
are, with the argument. Estimate: half a day for the audit.

### Phase 6 — A second real emulator, if it can be automated

tmux is the only emulator this repository can currently drive headlessly. Limit
the initial feasibility investigation to half a day; adding a working adapter
gets its own estimate after the automation boundary is understood:

- Ghostty and WezTerm both ship CLI/IPC surfaces that may allow scripted panes.
- Failing that, record the byte stream with `script(1)` — already proven in this
  session — and replay it into each emulator manually at release time, checking
  the two behaviours in the table above.
- If neither is practical, say so in `pluto-tui/AGENTS.md` and keep the
  single-emulator limit written down where the model's comment already states it.

## Candidate rules for AGENTS.md

`AGENTS.md` requires a new rule to be non-obvious, to have come up more than
once, and to be specific enough to act on. These remain candidates, not added
rules: establish repeated occurrence for each before promoting it. An unused
operation with the same risk is not evidence of a second incident.

1. **Never use a whole-display erase for an ordinary main-buffer repaint.**
   `CSI J` at the home cell is a scrollback move in tmux, not a discard. Sweep
   the rows the repaint owns with `CSI 2 K` instead. Deliberate purge-and-replay
   reconstruction has a different contract. (`0224c1b` demonstrates the defect;
   the unused `ClearVisible` variant is another exposure, not a second incident.)
2. **A fix that trades one symptom for its mirror image needs a round-trip
   test.** `2ba66f5` turned "transcript vanishes" into "transcript duplicates"
   and shipped for three and a half weeks behind a test that asked only whether
   the transcript came back.
3. **`VirtualTerminal` is a cache of tmux, not an authority.** A behaviour it
   asserts about a real terminal needs a measurement next to it, and the
   measurement belongs in the Phase 1 matrix.

## Open items this plan does not close

- ~~In a pane taller than the palette (about 30 rows), opening the palette still
  scrolls the transcript up by a few rows.~~ Closed. The eviction exemption and
  the restore trigger were both keyed on the overlay filling the viewport, so a
  shorter one evicted rows it only covers. Both now ask
  `overlay_is_restored_on_close`, which is the one definition they have to
  agree on: exempting without restoring loses those rows, restoring without
  exempting duplicates them, and the guard fails under each.
- `stale_rows_below` in `pluto-tui/src/driver.rs` carries a pane bound that no
  test reaches and no constructed frame triggers. Its comment says so. Phase 2
  may or may not generate a frame that reaches it; if it does, the bound stops
  being defensive and starts being covered.
