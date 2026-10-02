# Terminal rendering: make the oracle trustworthy and the invariants total

> Phase numbers in this repository's rendering work refer to this document.
> `done/RENDER_COORDINATION_STATE_MACHINE.md` is a separate plan with its own
> numbering; both are now complete. Nothing here completed its phases, or the
> reverse.

## An executable specification, and what it found

`pluto-tui/tests/rowspec/mod.rs` is the written contract and the reference
model; `pluto-tui/tests/transcript_preservation.rs` is the exploration over it.
The contract, the row categories, the row-identity domain and the two places
where a contract does not describe the code are in that module's documentation
rather than restated here, so they cannot drift from the checks that enforce
them.

The method changed deliberately. Before this, each defect was a reviewer's
example and a counter patched to fit it; eight rounds of that left a count that
was right about every example anyone had thought of. The reference model reads
no production bookkeeping — not `TranscriptPlacement`, not `ShellRows`, not the
watermark, not a calculated boundary, not what the backend emitted — and derives
its obligations from the actions applied. What it checks is the terminal.

### What it explored

| Layer | Domain | Result |
| --- | --- | --- |
| Bounded exhaustive, full vocabulary | 20 actions, depth 3, heights 1–4 × every startup floor | 21,646 sequences, checked after every transition |
| Bounded exhaustive, coverage and reconstruction | 11 actions, depth 5, six (height, floor) pairs | 133,931 sequences |
| Bounded exhaustive, compound frames | 11 actions, depth 4, from a prepared bounded replay, four (height, floor) pairs | 25,836 sequences |
| Generated | heights 1–11, up to 24 actions, proptest shrinking | 60,000 cases |
| Oracle | hand-built observations, one accepted and one corrupted per contract and per exception state | 15 paired tests |
| Audit | mechanical corruption matrices over four state grids — ordinary, covered, covered-with-blanks, preview — plus focused probes. Each grid deletes, duplicates and reorders every row of history and of the band, drops the block, moves the caret and purges without authorization, and judges each corruption against the state it deviates from | 279 valid accepted, 4,271 corruptions rejected, plus 26 probes |

Both exhaustive counts are asserted, so a change that prunes the domain fails
instead of proving less. Nothing outside these domains is claimed: no wrapping
(every row is narrower than the pane, by construction), and one width.

One input-contract rule bounds the domain, and it is the event loop's, not a
convenience: no ordinary *draw* happens while the coordinator has a
reconstruction pending (`LoopTimer::None if needs_draw && !resize_pending()`).
A preview and the settled reconstruction are the only frames in that window, so
an ordinary update between them is a state production cannot create. Exploring
it anyway produced three would-be exceptions in a row — each widening a predicate
to accept a screen no production sequence reaches — which is what identified the
rule as the honest statement. The blocked case is modelled too: a reconstruction
that defers disarms the timer, ordinary draws resume, and the first frame that
uncovers the transcript re-arms it.

The rule suppresses **draws, not changes**. Production keeps reducing events into
state throughout that window and previews the result, so a change is explorable
there and the next frame carries everything since the last one. The first version
of this rule suppressed both, which modelled a narrower application than the one
that ships — and hid a defect: with one change per frame, no frame ever both grew
an overlay over band rows and appended cement.

### The predicates are positional, because counting accepted corruptions

A review of the first version found four predicates that accepted observations
that were plainly wrong, and it was right about all four. Counting rows is not
enough: history `[A, "", B]` and history `[A, B, ""]` hold the same rows and the
same number of blanks, and only one of them is the transcript.

Both places the transcript can be are now compared as *sequences*:

- **History is exact.** It holds the shell's banked output followed by a prefix
  of the retained rows, and nothing else — no padding, no volatile row, no row a
  bounded replay dropped. One comparison replaces five loose checks and makes a
  blank row's *position* observable.
- **The band is a located window.** The screen is the shell's remaining rows,
  then padding, then `retained[start..end]`, then the visible volatile rows. The
  window's bounds are found by trying every reading and requiring the rest of the
  screen to account for itself, so a blank at its edge stays ambiguous without
  costing the positions inside it. Where two readings are both consistent — a
  scenario that repeats a token deliberately — the observation is accepted if any
  of them satisfies the contracts, so a failure means none does.

That turned three counting allowances into structural ones:

| Was | Accepted | Now |
| --- | --- | --- |
| "a notice is present somewhere" | a notice that only reached scrollback | the newest row is *in the band*, by index |
| "absent rows ≤ the tallest pane's height + appends" | three rows erased above a two-row block in a five-row pane | the absent rows are two named runs, and when the pane has room for everything, both must be empty |
| "blanks in history ≤ blanks owed" | a blank moved from between two rows to after them | the exact sequence |

Each is checked in both directions by a paired oracle test: the correct
observation accepted, the corruption rejected. Four of these corruptions were
accepted before, and the loss rule below and the band-membership rule are the two
that a mutation shows biting on the driver as well as on synthetic input.

### One loss rule, because three overlapping ones bounded nothing

Contracts 3, 4 and 5 all constrain how much of the transcript may be missing, and
they were enforced by three clauses that between them left a hole:

| Clause | What it said | What it missed |
| --- | --- | --- |
| "nothing is covered" | with no overlay, nothing may be missing | silent the moment an overlay exists |
| "everything fits" | when the pane has room for every owed row, nothing may be missing | silent when it does not — so an unchanged repaint erased its whole visible band and passed |
| the capacity deficit | the pane cannot hold every owed row, so some may be missing | re-earned on every frame: the deficit that explained the rows *already* covered was granted again, so a pane **growing** under an unchanged overlay could delete a visible row |

Both gaps were found by review, in that region, and neither is reachable by more
generated cases — a predicate that accepts a corruption accepts it at any sweep
count.

A fourth attempt bounded it by how much the band *changed*, and that was wrong in
the other direction: an append into a pane with room to spare, or an overlay opening
into padding, each "lost" band rows and each bought a deletion with it. Spare
capacity is not coverage.

There is one rule now, scoped by the transition, and the quantity is
**occupancy**:

```
absent_before \ history ⊆ absent_now          (without band replacement)
carried_absent = 0 on repaint; otherwise count(i ∈ absent_before where i ≥ banked)
allowed = 0                                   Caller replay or settled uncovered frame
allowed = carried_absent                      overlay-free live-only preview
allowed = max(carried_absent, owed - room)     covered frame
```

A row is covered only when the band has no room for it, so occupancy bounds loss
under an overlay. Canonical repaint clears carried absence; an unchanged band may
preserve it. Successful reconstruction and settled uncovered frames require zero
absence. An overlay-free live-only preview may carry prior absence but cannot grant
new loss from spare capacity. If an overlay is present during preview, occupancy
also bounds rows it newly covers.

The first half is identities rather than a count, because a count cannot say which
rows. A grow-only preview that swapped a visible row for a covered one kept the
number missing and lost a row nothing had authorized hiding. It is gated on the one
thing that legitimately reveals a covered row: a frame carrying fresh cement, whose
overlay repaint replaces the band from the canonical frame. Gating it on nothing
rejected an append that correctly got its band back once the shell's rows had
banked; a close needs no gate, because it carries no absences in at all.

Four exceptions went with the clauses they propped up: `everything_fits`,
`band_grew_while_covered`, `presence_suspended` (a shrink's clipped rows are the
band it lost) and the preview's delta rule.

Eighteen mutations across the rule and its inputs, each caught: both halves dropped,
the bound taken from the band's change instead of its occupancy, the shell's rows
left out of the band, the identity gate removed or left ungated, the carried set
dropped, a close carrying an allowance, an uncovered frame claiming coverage, and the
term-by-term variants. Several survived their first probe and the probes were
strengthened rather than the survivors excused. One survived until the 60,000-case
sweep found it — a close on a frame that failed part-way carried absences it had
just restored — and it is a named regression now, because the default sweep count
does not reach it.

The eighteen are the earlier Phase 2 campaign. A 2026-09-27 review follow-up added
four checks: restoring the uncovered allowance, retaining old credit after a band
repaint, allowing loss after successful replay, and changing the carried-row bound
from `>= banked` to `> banked`. Each was caught by its focused probe or preview
matrix.

### Exceptional states are scoped, because blanket ones excused everything

A second review audited the exception states rather than the ordinary path, and
found the ordinary path sound — 45 valid observations accepted, 564 targeted
corruptions rejected — while every *exception* leaked. Each was written to excuse
one thing and excused everything beside it, because each was an early return.

The demonstration: a renderer mutation that erased the composer after every
resize preview passed all 21 spec tests, both exhaustive searches included. A
preview does not place the transcript band; redrawing the volatile block at the
new size is the whole of what it is for.

Eight states, each now with named affected rows, a lifetime, and obligations it
cannot suspend. Two stopped being exceptions altogether: a clipped shell row is
removed from the model rather than excused, and a failure that never fired is
just an ordinary frame.

| State | Excused, wrongly | Excuses now |
| --- | --- | --- |
| Resize preview | the composer, the cursor, duplication, the transcript | the band's *position* only — it may float above the block. An uncovered preview carries prior absence only; an overlay can create coverage under current occupancy |
| Shrink clipped rows | every row, for ever, including ones appended later | **deleted** — a shrink is a band that lost rows, which the one loss rule counts directly |
| Shrink clipped shell rows | shared the above lifetime, though nothing ever redraws shell output | nothing — the model truncates its own shell instead, so the rows stop being owed rather than being excused |
| Coverage "everything fits" | erasing visible rows once older rows had banked, and dead shell rows after a reconstruction | **deleted** — the one loss rule above replaced it, because it said nothing in the state where an overlay is up and the pane cannot hold every owed row |
| No-offset allowance | a row in history *and* the band at once | **deleted** — the driver refuses the frame and the coordinator replaces history, so a gap in scrollback is a defect in every state |
| A row appended under an overlay | blank rows, and any row after a reconstruction renumbered the sequence | the row by identity, blanks included |
| Injected output failure | conflated "never fired" with "error swallowed", and a non-firing frame lost its notice obligation | nothing — the backend reports whether it fired, and a non-firing frame is an ordinary update |
| A resize notification | any operations that cancel out in the final text | nothing — the operation log must be empty |
| Band growth under an overlay | named only a shrinking block, so a shrinking *overlay* asserted that a row nothing redraws is on screen | **deleted** — a band that grows back contributes no coverage, so the rows stay explained by the transition that covered them |

Each is checked in both directions by an oracle test under `oracle::exceptions`,
and by `rowspec::audit` — the audit's own probe layer, adopted whole rather than
paraphrased. The two layers find different things: hand-built pairs test the
contract a predicate names, and the matrix tests every row of every fixture. The
matrix is what caught the second preview gap after the first had been fixed.

**Forgiving placement is not forgiving loss.** The first attempt at the preview
exception stopped running the placement rules altogether, on the grounds that the
band's position is the previous layout's answer. It is — but "the remaining rows
form a valid window" does not establish that the owed rows are still there, and a
shorter window is still a valid window. A preview that erased the transcript,
kept the composer and re-parked the caret passed all 25 tests of the previous
round.

An uncovered live-only preview can bank rows displaced by a taller live block,
and an overlay present during preview can cover rows as its occupancy grows.
Without an overlay, preview loss is carry-only: rows absent afterwards must be
rows already absent before it ran, tracked as retained indices. A close preview
therefore carries old absence until settled reconstruction. Covered previews also
use current occupancy. A transition that establishes no coverage of its own (a
resize notification or a frame that failed part-way) leaves the carried set alone
rather than emptying it. Four added probes cover uncovered banking, overlay growth,
overlay-close carry, and history loss after successful replay.

### Divergences it found, and the fixes

Every one of these was invisible to the 155 driver tests and to the 1024-case
sweep. Each has a named regression in `transcript_preservation::regressions`.

| Divergence | Cause | Fix |
| --- | --- | --- |
| A purge left the shell-row count standing, so a later repaint scrolled rows it believed held shell output — blanks — into history behind the real thing | `ClearVisibleAndScrollback` erases the display too, and nothing said so | The purge resets `ShellRows` |
| The placement floor held the live block one row down after the band had banked the shell's rows, and the next append scrolled that row — a blank nothing owned — into history | `InlineViewport::shell_floor` recorded *where startup happened* and never moved, duplicating a fact `ShellRows` already tracked | `shell_floor` deleted; the driver passes the surviving count, one owner |
| The block sat below more rows than the pane held, and the append scroll banked the difference | the anchor was a *cumulative* total of every row ever appended, which only equals the rows above the block while none of them has left — and they leave three ways it could not see | `InlineViewport` is told the rows that are actually above the block (`ShellRows` + `TranscriptPlacement::outstanding`) instead of accumulating |
| Closing an overlay over a grown block banked a transcript row *over* a surviving shell row, losing it, and left the closed overlay's own row on screen at row zero | the restore budgeted the band without reserving the shell's rows, and swept from below row zero | The restore evicts the shell's rows first — they are the topmost, so a transcript row banked ahead of one is out of order — and the sweep starts where the band does |
| A volatile overlay row reached native scrollback | a shrink destroyed displayed rows while the placement still counted them, which put `run_start` above where the shell's rows ended; the eviction bounded by it stopped short, the block painted over a shell row the count still claimed, and the close then banked the overlay's row as that shell row | `TranscriptPlacement::clipped_by_resize` moves what the pane dropped out of `displayed` |
| After a shrink the scroll region's bottom was the *old* live top, which the terminal refuses outright — so the `NewLine`s scrolled the whole screen instead of the band | the region was derived from placement that had not been reconciled with the new pane | Every band scroll is bounded by the pane |
| A frame after a failed one rewound from a caret the failure's cleanup had moved | the relative paths assume the previous frame parked the caret | Nothing in the driver. An output failure ends its rendering lifecycle, which is now written on `FrameDriver` and enforced by the harness, because the alternative is not enforceable — see below |

The third is the root cause of the padding class, and the plan's own note that
"the padding defect is older than this work" was right: one of the driver tests
asserted `history == ["", ""]` — two blank rows banked — under the name
`transition_a_startup_floor_banks_no_transcript_rows`.

**This changes visible placement.** The live block now descends past the shell's
output while the pane has room, instead of scrolling one shell row into history
per cemented row. That is the behaviour `InlineViewport`'s own documentation
described, and six driver tests encoded the old shape; each was updated with the
reason. `profile_startup_floor_append_workload` measures it: four turns below a
six-row startup floor cost zero terminal scrolls and bank zero rows, against 15
and 15 before.

### An output failure ends the driver's rendering lifecycle

The first version answered the caret defect with a `recovering` flag that forced
the next frame to place itself absolutely. The review showed why that is not an
answer: the failure injection retried an *unchanged* frame, so it never reached
the code that moves rows. Give the frame one new cement row and the retry banks
it twice — and no flag can undo an eviction, because native scrollback is
append-only.

So the contract is the stronger one, and it is now written on `FrameDriver`: an
`Err` from any `render*` method means the driver must not be rendered again.
Three reasons, none of them recoverable — a row already scrolled into history
cannot come back; a reconstruction that issued its purge and then failed has
*emptied* scrollback, and only the frame that did not finish would have replayed
it; and the caret is wherever the backend refused. `pluto-cli` already implements
this: `event_loop` propagates, restores the terminal and exits. The flag was
removed rather than left implying a guarantee it could not provide.

The specification enforces it: `Action::FailDuring` injects into a frame that
appends, grows the live block or opens an overlay, asserts the error reaches the
caller, checks the three things a partial write still may not do — rewrite
history, bank a volatile row, bank an invented one — and then halts the sequence.

### Mutation results

Applied one at a time, each restored before the next. Only failures the mutation
introduced are counted. The first eight were re-run against the positional
predicates; the results below are those.

| Mutation | Caught by |
| --- | --- |
| Purge does not reset `ShellRows` | its regression + all three sweeps |
| Placement counts only displayed rows, not covered ones | 5 driver tests |
| A shrink does not release the rows it destroyed | its regression only |
| The restore does not evict shell rows first | its regression + the depth-5 sweep |
| Restore places one row too many | 4 driver tests |
| `cement_inline_rows` off by one | 11 driver tests |
| The clip's surviving count off by one | 10 driver tests |
| The overlay repaint places one row fewer | 9 driver tests + the spec, via both new rules |
| The band scroll unbounded by the pane | its regression + the depth-3 sweep, through the new scroll-region check |
| The overlay repaint's stale-row sweep removed | **survives** |
| The live block pinned at a fixed floor (drawn from the profiling assertion) | the new profiling workload |
| A frame is never refused / the hidden-row comparison off by one / only rows above the band counted as hidden / the emission advanced before the request / a close not recognized as one / the reason swapped | driver tests + the coordination tests |
| The coordinator ignores the request / discards its bound / reports `Complete` / does not record a deferral as blocked / never re-arms a blocked request | the coordination tests |
| The band-growth excuse dropped, applied to every append, or outliving the close or a replay | its audit probe + the sweeps |
| The preflight reads the coverage it found, not the coverage it leaves | the compound layer + its regression + a driver test |
| `live_top` loses its bottom anchor / `rows_above` loses the rows being placed | 9 and 21 driver tests, once each expression had one owner |
| A blocked request is re-entered by every refusal / a reconstruction discharges nothing / a completed reflow leaves a block alive | the coordination tests + the reflow-state test |
| The one loss rule dropped, the old capacity formulation restored, the allowance overstated by one, the carried set dropped, a close carrying an allowance or a band delta, an uncovered frame claiming coverage | the covered and preview matrices + their probes + the sweeps |

Two survive, and both are reported rather than explained away:

- **Crediting the close's repair to the change that sets the overlay to zero.**
  A harness mutation, not a production one: it makes the oracle *stricter* — the
  excuse is dropped a frame earlier — so it can only fail if the driver
  legitimately leaves a row absent in that window. A grid search over pane
  heights, startup floors, overlay heights and append counts (about 500,000
  sequences) found no such state. The distinction is right, and it is not
  load-bearing in the explored domain.
- **The overlay repaint's sweep.** With the block placed below the rows that will
  be above it, the repaint's run is top-aligned at the shell's rows, so the
  sweep's range is provably empty. It is kept for the same reason `run_start` is
  kept as a second bound, and recorded here rather than claimed as covered.

The band scroll's pane bound was a survivor in the previous round, on the grounds
that a refused region evicts the same rows and the frame repaints over the
difference. That reasoning was not wrong so much as untested, and the way to test
it was to stop inferring the loss from the rows and assert the *operation*: a
scroll region whose bottom reaches past the pane is refused by `VirtualTerminal`
and by tmux, so every transition now checks that no frame sets one. Finding a
sequence that reaches it took a search over a grid of pane, floor, overlay and
reshape sizes — the first two reorderings of the old regression both passed with
the defect restored, which is the difference between a guard and a decoration.
The shrink has to be to a single row with a transcript row displayed; that is the
named regression now, and `Reshape(1, Complete)` is in the exhaustive vocabulary
so the depth-3 sweep reaches it as well.

Two mutations were not restored, because both named code that should not exist.
The viewport rollback on a failed frame was written for the cumulative anchor, and
with the anchor gone there was nothing to roll back. The `recovering` flag was
written for a retry the lifecycle contract forbids, and could not have made one
safe. Both survived, and both were deleted rather than kept unexercised.

Three predicates were also deleted rather than kept: the "no unknown row in
history", "no volatile row in history" and "a dropped row is absent" checks are
consequences of history being compared as an exact sequence, so keeping them
would have been three ways of asserting the same thing.

### One reconstruction owner, and what it took

The specification named two places where contract 2 — only an authorized
reconstruction may replace history — did not describe the code. Both were driver
decisions: an ordinary update was promoted to a reconstruction whenever
`on_resize` had armed `pending_resize`, and the overlay-close path purged when
`canonical_offset()` was `None`. The second was the sharper one. After a bounded
replay no offset describes what native scrollback holds, so the overlay repaint
has no prefix to protect and an append fell back to the band scroll — which banks
past the rows the overlay covers, putting native scrollback out of canonical
order until the close rebuilt it.

The driver had three options and could reach only two: bank out of order (what it
did), freeze the band and lose a durable notice (the failure the repaint exists to
prevent), or reconstruct immediately — which needs authority it does not have.
The third is now available, because the driver no longer needs the authority: it
*asks*.

- `FrameDriver::render*` returns `FrameOutcome::{Drawn, ReconstructionRequired}`,
  `#[must_use]`, with a typed reason — a covered append with no offset, or an
  overlay close with no offset. The question is asked before anything moves: not
  the emission watermark, not the coverage record, not the viewport. A driver test
  asserts all three are unchanged after a refusal, and it is what catches the
  mutation that advances the watermark first.
- `pending_resize`, `on_resize` and `resize_reflow_max_rows` are gone from the
  driver. It holds no schedule and no row cap, so there is nothing for it to
  promote a frame on the strength of. Callers must use
  `render_reflow_with_emission` for `ResizeReflow`; `render_with_intent` checks
  this with a debug assertion.
- `ActiveRenderer` answers every refusal with its own reconstruction:
  `state.reflow_frame` applies the retention bound, keeps the root header outside
  it, and reports the `ReplayScope` that describes the result. One policy, for the
  reconstruction it schedules and the one a refused frame asks for.
- A deferral still keeps its request. An overlay filling the viewport leaves
  nothing to replay into, so the reconstruction reports `Deferred`, the timer
  disarms — retrying would reformat the bounded history every quiet period — and
  the first frame that uncovers the transcript re-arms it.

`Reference::order_broken_while_unmapped` and the history-subsequence predicate it
enabled are deleted. History is now an exact prefix in every state, and
`an_append_with_no_offset_is_reconstructed_rather_than_banked_out_of_order` — the
sequence the sweep minimized, which reported `native scrollback row 2 is
"t1004==", not the "t1003="` before the fix — passes against the strict predicate
and asserts that it still reaches a refused frame.

#### One frame, several changes

A review reproduced three defects this work had left. The first is the one that
matters, and it was invisible for a structural reason worth recording.

**The preflight asked the wrong question.** It read the coverage the frame
*found*, not the coverage the frame *leaves*. One frame can grow an overlay over
band rows and append cement at once — a palette widening while a tool receipt
cements — and then it creates the hidden row and banks past it in the same render.
Asking `hidden()` saw nothing, drew it, and native history went out of canonical
order permanently: `c10` left the display without reaching scrollback while `c11`
was banked behind `c09`. The check now predicts where the block will land and asks
what *that* hides.

The prediction is not an estimate. A bound would be wrong in the direction that
matters — a block placed lower hides more rows, so the highest possible top
under-counts exactly the case being caught — so `geometry::live_top` and
`FrameDriver::rows_above` are now single owners that the layout and the preflight
both call. They were two copies first, and two mutations survived against the
copies precisely because nothing could tell them apart; with one owner each, the
layout's own coverage catches both (9 and 21 tests).

**The specification could not have found it.** Every layer applied one change per
frame, so the frame in question did not exist in any of them. The harness now
separates the two the way production does — `Action::Change` mutates and draws
nothing; `Draw` renders everything since the last frame — and the new compound
layer, started from a prepared bounded replay, reproduces the exact symptom from a
sequence it finds itself:

```
Change(Append) ×4, Draw, Reconstruct(Bounded),
Change(Append), Change(Append), Change(Overlay(2)), Draw
  -> native scrollback row 1 is "t1004==", not the "t1002"
```

That separation also corrected the input-contract rule of the previous round,
which suppressed changes as well as draws, and three of the harness's own facts
that had been credited to the wrong moment:

| Was credited to | Belongs to | Why it matters |
| --- | --- | --- |
| the append | the frame that draws it | a row no frame has carried is not expected on the terminal, so a preview between the two was blamed for losing it |
| the change that sets the overlay to zero | the frame that performs the close | an overlay set to zero and back with no frame between closed nothing, and the repair excused rows still covered |
| the change that shrinks the block | the frame that draws the narrower block | the band gains rows when a frame draws them, not when the model records them |

And it falsified a premise. "A preview covers nothing, so it cannot make a row
disappear" was true while every change was drawn immediately; once a change can
precede its draw, a preview is the first frame to draw a grown overlay and
legitimately covers what its band cannot hold. The delta rule is therefore bounded
by the band's *capacity* rather than waived: with room for every owed row, nothing
may go missing, which is the case it was written for. Both halves are
mutation-checked, the capacity bound included — overstating it by one is caught.

**The coordinator kept two stale states.** A blocked request was re-entered by
every refused update, formatting the bounded history again only to rediscover the
same overlay: `mark_blocked` disarmed the timer, and the refusal route reached the
same work by another door. And a reconstruction that ran discharged only the
scheduled path's bookkeeping, so a refusal-driven replay left a timer armed for a
duplicate purge and a completed replay left `blocked` set. A refusal while blocked
now draws the volatile block and places no history — what the deferral does after
formatting a replay it discards — and `mark_reconstructed` discharges the request
whichever door it came through.

#### The coordination boundary is tested at the coordinator

Driver tests can show that a frame is refused. They cannot show what answers the
refusal, which history the answer replays, or whether a blocked request survives,
because none of that is in the driver. `ActiveRenderer` is therefore generic over
its backend, and `runtime::renderer::coordination_tests` drives the real
coordinator over a `VirtualTerminal`: a covered append after a bounded replay
loses no row and duplicates none, in canonical order, at the covered frame and
again at the close; a two-row cap replays the session header that a plain suffix
could not contain; and a deferral stays pending, stops retrying, and is re-armed
by the frame that uncovers the transcript.

Eight coordination mutations, each caught: the request ignored, the retention bound
discarded, the reported scope replaced by `Complete`, a deferral not recorded as
blocked, no frame re-arming a blocked request, a blocked request re-entered by
every refusal, a completed reconstruction discharging nothing, and a completed
reflow leaving a block alive. Seven driver-side mutations, six caught — a frame
never refused, the hidden-row comparison off by one, only the rows above the band
counted as hidden, the emission advanced before the request, a close not
recognized as one, the reason swapped — and one survivor, reported below.

#### The cost, measured

`profile_covered_append_under_bounded_history_workload` drives the real
coordinator through twelve tool receipts arriving under a filtered palette in a
fourteen-row pane, with the transcript longer than the row cap.

| Row cap | Purges over 12 covered appends | Terminal scrolls while covered |
| --- | --- | --- |
| 10,000 (shipped default) | 0 | 0 |
| 12 (made to bite) | 6 | 108 |

Under the shipped cap the replay is complete, so an offset exists and a covered
append is an ordinary frame: the request costs nothing. Under a cap that bites,
each covered append carrying cement costs one bounded replay — one, not a retry
loop, which is what the assertion pins. The per-reconstruction cost is the cap's
to bound, which is what the cap is for.

### Terminal-model verification, and a divergence in the model

`pluto-cli/tests/tmux_terminal_conformance.rs` drives the production encoder
into a bare tmux pane — `cat` on a byte file, no shell prompt and no echo — and
compares tmux's ordered history and visible rows against `VirtualTerminal` fed
the same semantic commands. A unique OSC title at the end of each byte stream
is the completion marker; the test polls for tmux to parse it before capture.
Captures preserve trailing spaces, pad by display width, and are checked against
`history_size`, exact geometry, cursor position and visibility. Each probe feeds
once into a fresh pane so a respawn cannot masquerade as a continuation.

The scoped matrix covers all 14 `TerminalCommand`/clear-mode effects at seven
layout-produced cursor contexts: 98 command/context cases, plus explicit text,
clear-shape, margin, and persistent-sequence controls. The matrix passes on
tmux 3.6b. The real `FrameDriver` fixture exposed a production defect:
appending cement through a one-row logical band lost the new row without
banking the previous cement row. The driver now borrows a second physical row
for that scroll and repaints it inside the same synchronized transaction.
The logical band, placement accounting and reconstruction policy stay unchanged.

It found that the model was wrong. tmux banks the row that leaves a scroll
region **whatever the region's bounds** — measured at `[1,4)`, `[2,5)` and
`[0,3)`, each leaving `history_size` at 1 holding the row that left.
`VirtualTerminal` banked only when the region's top was row zero, which is what
`alacritty_terminal` does and what the table further down this document recorded
— from a measurement that only covered `top == 0`, where the two rules agree.

The same matrix found two additional rules the model had not represented:
tmux ignores an equal-bound, one-row DECSTBM request, so a newline in the
`[0,1)` band advances into row one rather than scrolling row zero; and a clear
at home banks only the screen prefix through its last written row. An explicitly
written row of spaces and blank rows inside that prefix are retained, while an
untouched or fully erased blank tail is not. Partial erases retain the used-row
flag even when the surviving prefix is blank. Five erase-then-clear sequences
measure that distinction; the model also clips and pads its row flags alongside
its deterministic resize grid. It also clamps `MoveUp` to the top margin when the
cursor is inside an active scroll region; the boundary sequence was what
exposed the prior model's move into row zero. `VirtualTerminal` now models these
measured rules. The one-row rule is production-reachable in the driver append
path. Eight driver transition fixtures cover batched append, reconstruction,
live growth, shell coverage, overlay append lift, close eviction, and pane
heights one and two. They compare exact model and tmux history and screen rows,
and verify that every borrowed volatile row is repainted.

Mutation checks restored the ignored one-row scroll defect (unit and tmux
failures), skipped the second reconstruction scroll (missing `c01`), changed
the physical-height boundary from `> 1` to `> 2` (two-row pane failure), and
retained flags on erased rows (both focused unit guards failed). Earlier matrix
mutations restored blank-only `ClearVisible` and shortened its banked prefix
by one; both were caught. All mutations were restored.

`profile_narrow_band_append_workload` measures the production driver API at
this boundary. Four appends issue 108 commands, write 112 payload bytes, scroll
four times and bank four rows. The new command counter includes cursor moves
and erases, whose cost is invisible to the existing payload/newline counters.

Only tmux 3.6b was measured for these driver contracts. iTerm2, Ghostty and
Apple Terminal remain unverified. Phase 6 initially left WezTerm untried;
the separate [headless investigation](WEZTERM_HEADLESS_FEASIBILITY_HANDOFF.md)
subsequently measured its observation path and foundational operations.
Those measurements do not yet cover the driver contracts above.

### What remains

- Nothing in this plan. The items below are stated behaviours and known
  limits, not open work.
- Filtering an overlay shorter does not redraw the transcript into the rows it
  vacates, and a block that shrinks back does not descend again; the transcript
  returns at the close. That is existing intended behaviour
  (`an_overlay_shrinking_back_does_not_reclaim_rows_it_never_redrew`), it is a
  placement question rather than a preservation one, and changing it is Phase 4
  of the coordination plan. The specification's liveness check is therefore
  scoped to the transition that appends, which is what contract 6 states.
- A blank retained row cannot be distinguished from padding in rendered text, so
  its preservation is checked by counting rather than by position. Losing one of
  two rows that share a token while duplicating the other is unobservable to any
  oracle over rendered text.
- The blank-row limit bites specifically *while coverage is hiding rows*, and the
  covered matrices are built to say so rather than to hide it. Deleting a visible row
  from a transcript that also holds a blank retained row leaves a screen that is a
  valid rendering of a different legitimate state — the blank one shown, the deleted
  one covered. So the deletion matrix uses unique rows, a second matrix runs the blank
  fixtures under every other corruption, and
  `audit_a_blank_retained_row_hides_a_deletion_under_coverage` asserts the limit
  directly, so that if it ever becomes observable the probe fails and says the matrix
  can be widened. The exclusion is measured, not assumed: putting blanks back into the
  deletion matrix reports 28 accepted corruptions.
- The **repeated-token** limit was the same shape and is gone. The occupancy bound
  closed it — a band with room for one row cannot be showing two, whatever they say —
  so repeats are back in the covered matrices.

## Phase 2 is green

Branch `wip/transcript-preservation-property` carries Phase 2's ordered
preservation property, the seeds that reproduce it, and the driver tests below.
The 1024-case sweep passes, with the oracle unchanged — `repaint_invariants.rs`
is untouched by the work that made it green.

It found eight transcript-loss defects that every existing gate missed, the
last of them during this pass:

| Defect | State |
| --- | --- |
| Pending cement skipped when the live block fills the viewport — the append was emitted only when rows remained above the block, while the watermark advanced regardless | Fixed, `bank_rows` scrolls it into native history |
| The same flush banked one blank row per viewport row | Fixed by writing a screenful at a time and scrolling out exactly what was written |
| Covered cement dropped when the live block grew under an overlay — the restore had no rows to redraw into, and the eviction exemption meant it was never banked | Fixed; `Coverage` records the cement count at coverage so rows already in native scrollback are distinguished from rows cemented while covered |
| A live row reached native scrollback | Fixed. `bank_rows` wrote each row over the cells the previous frame left, so a cement row shorter than the one beneath it carried that row's tail and the pair was banked as one line. Not `stale_rows_below`, which was the wrong first guess. Guarded by `banking_a_short_cement_row_does_not_carry_the_row_beneath_it`. |
| The restore redraws rows already in native scrollback (seed `0b2b8ca1…`, width 40, height 29: `✗ FAULTED` twice) | Fixed by `ReplayScope` and `canonical_offset()`: an offset that cannot index what scrollback holds reconstructs instead of restoring |
| The shrink repair evicted transcript rows and recorded none, so a later overlay close re-banked one (seed `4e5ea5f9…`, width 10, height 10: `✓ Ra…$ ls` twice) | Fixed by `scrolled_without_writing` |
| A startup shell floor's blank rows were counted as transcript, so the restore skipped two real rows and left the transcript below a blank band (`palette_open_close_restores_transcript_after_full_height_surface`) | Fixed by `appended_through_band`, which counts what a scroll reaches past the rows above the transcript |
| Cement appended into the band while an overlay covered older rows put native scrollback out of canonical order, losing a row and duplicating another at the close (seed `044926bf…`, width 12, height 26: `a` twice) | Fixed by repainting the band instead of scrolling it while an overlay is up. Constructed from the representation below before the sweep reached it; guarded by `transition_cement_under_a_short_overlay_is_repainted_rather_than_scrolled` and the named seed `cement_under_a_palette_does_not_bank_past_the_rows_it_covers` |

One further defect was found while making the accounting honest, and is fixed
with it: a reconstruction whose live block fills the pane has no band to replay
into, so it purged native scrollback and then discarded the whole replay. The
deferral covers the overlay case; an ordinary block that tall — a streamed
answer during a resize — reached this one. `write_rows_into_history` now banks
it, and `a_reconstruction_with_no_band_banks_its_replay_instead_of_dropping_it`
fails without that.

### Placement, not a count

`TranscriptPlacement` partitions the rows placed so far into four contiguous
ranges — banked, hidden, displayed, hidden:

    [ 0 .. banked )                        in native scrollback
    [ .. covered_before )                  hidden ahead of the band
    [ .. displayed )                       in the band above the live block
    [ .. covered_after )                   hidden below the band

`banked` rises when a scroll evicts, off the front of the band; the displayed
run shrinks from the back when an overlay grows over it, and moves forward when
a repaint places newer rows. Every site that scrolls, writes or repaints —
the append band, the shrink repair, the flush, the purge, the overlay repaint,
the restore — states what it moved, and none may lose a row.

The covered rows are counted on both sides because they arrive on both sides;
the section after next is why.

`banked` is an offset into *the sequence the terminal actually holds*, which is
the canonical transcript only while `canonical_prefix` is true. Ordinary appends
keep that true; a bounded replay does not. `render_history_tail` keeps the root
header and truncates the middle, so what the terminal holds is neither a prefix
nor a suffix of the canonical rows. `canonical_offset()` returns `None` there,
and a consumer that cannot index must reconstruct rather than restore.

### Why a geometry-derived count could not work

Four shapes were tried before this one and all four failed. The decisive one was
`banked = transcript - min(transcript, live_top)`, preserved on
`wip/accounting-candidate-derived` with its own refutation test so the failure
can be inspected rather than taken from this note.

Its refutation is not that it computes the wrong number but that it names the
wrong rows. In a six-row pane holding `c01`-`c05` and a composer, opening a
three-row overlay leaves `c01`-`c03` displayed and covers `c04`-`c05`; the
derived count reads the block moving up as two rows having scrolled out and
claims a banked prefix of `c01`-`c02`. The close then restores from a different
end than the one that was covered. Covering and scrolling are different
operations on the same sequence, and geometry cannot tell them apart — which
rules out the whole geometry-only family, not one formula in it.

Populations and band height cannot identify evictions either. For a band of

    [blank, blank, c01, c02, c03]

two scrolls evict no transcript row, because evictions come off the top of the
region and the shell-floor blanks are there; `min(scrolled, displayed)` predicts
two. That is why `displayed` is maintained rather than derived, and why the
alignment it assumes is stated rather than hoped for: the displayed rows occupy
an unbroken run of screen rows ending immediately above the live block, because
the inline writes fill exactly up to the new live top and each append scroll
writes at `area.y - 1`. The one place that does not hold is under an overlay,
where nothing fills the gap as the block moves down — which is why the repaint
below sweeps the rows the run vacates instead of assuming they are empty, and
why where the run *starts* is tracked rather than inferred from its length.

### Coverage: the band is repainted, not scrolled through

`banked` has to name a genuine prefix of the canonical rows, and coverage is the
second thing that can end that — the first being a bounded replay.

An overlay shorter than the pane leaves a band above it, and cement keeps
arriving into that band: a tool receipt, a turn-boundary notice. The rows the
overlay hides sit between what scrollback already holds and anything appended
now, so an eviction after such an append banks a row out of canonical order.
Native scrollback reads `c01 c02 c03 c06` while a count of four claims
`c01`-`c04`, and the close then skips `c04` and draws `c06` twice.

The decisive constraint is that **scrollback is append-only**, so this is not
repairable afterwards. Three candidates were implemented before that was clear:

| Candidate | Refuted by |
| --- | --- |
| Freeze the band whenever an overlay is up — write nothing into it | `refresh_removing_active_model_waits_for_the_multistep_turn_boundary`. It drives a model picker open across a turn boundary and asserts the notice that the turn finished is on screen; under the freeze it was invisible until the picker closed. A durable notice has to appear when it arrives. |
| Freeze it only when rows are actually hidden | The same test. A picker tall enough to hide rows is the ordinary case at 140x40, so the liveness loss was the same. |
| Let the append happen, detect the eviction that crosses the hidden rows (`detached`), and purge-and-replay at the close | The sweep's first property, append-only. A purge is a repair that rewrites scrollback, which is the one thing it may not do. It found this as seed `044926bf…` within one run. |

What satisfies all three at once is to stop scrolling cement through the band.
While an overlay is up, cement is placed by **repainting** the band with the
canonical rows that fit — `canonical[banked..]`, its tail, as many as `area.y`
holds. A repaint evicts nothing, so `banked` cannot move and stays a prefix; the
newest cement is on screen as it arrives; and no purge is needed, so scrollback
stays append-only. Rows that no longer fit become `covered_before` and the close
places them.

The band is `[0, area.y)`, the same region the append scroll takes. The repaint
sweeps the rows above what it places, because nothing fills the gap when the
block moves down while an overlay is up: the band is not bottom-aligned there,
and a stale row left above it is exactly the duplicate this is all about.

It does still scroll, in one case and for one reason: the rows it takes that
hold the shell's own startup output. Those are not transcript, so evicting them
cannot put a transcript row out of canonical order, and it is what the append
band has always done with them — whereas painting over them loses them. The
bound is `shell_floor.min(run_start)`, and the same bound governs the rows an
overlay covers as it grows. Everything else above the run is renderer-made
padding, and banking that is the defect at the top of this page.

Covered rows are counted on both sides of the band for that reason —
`covered_after` when an overlay grows upward over what was displayed,
`covered_before` once a repaint has moved the band on to newer rows.

Three defects in the repaint were found in review after it was first written,
none of them by the gates above; each now has a test that fails without its fix.

| Defect | Fix |
| --- | --- |
| The repaint swept the rows above what it placed and wrote over the rest, deleting the shell's own output. "The append scroll owns this band" does not license that — the scroll *preserved* those rows by moving them into scrollback. | The repaint scrolls them out instead, by exactly the number of rows the run grows upward. They are not transcript, so evicting them cannot put a transcript row out of order, and it is what the append path already did with them. |
| The repaint measured its tail with `banked` even when `canonical_prefix` was false, so after a bounded replay it drew a row scrollback already held. `canonical_offset()` returning `None` means exactly that no such mapping exists; this was a new consumer that did not ask. | It asks. With no offset the band is held and the close rebuilds, which is what an unknown offset already made it do. |
| `covered_above` compared the displayed *count* with the block's new top, which assumes the run starts at row zero. With a startup floor holding a one-row transcript at row three, a block arriving at row two hides it entirely while the count still claimed it showing. | It compares against where the run starts — `previous_top - displayed` — since every writer leaves the run ending below the previous live top. |

The second and third are the same mistake in different places: a count used as
if it were a position. That is what this section of the plan is about, and it
still caught the author twice.

A second review round found three more, two of them regressions introduced by
the fixes above. Each was compared against the pre-change driver before being
called a defect, which is what separated them:

| Defect | Baseline | Fix |
| --- | --- | --- |
| The lift treated every row above the run as the shell's, so filtering an overlay and then cementing banked a bandful of blank padding | banked one blank | Bounded by `shell_floor.min(run_start)`: only `[0, shell_floor)` was ever the shell's, and after the band has scrolled the rows above the run are exactly its un-evicted rows. Now banks none. |
| An unknown offset held the band, so a notice arriving mid-turn stayed off screen until the overlay closed — the same liveness failure that ruled out freezing | showed it | Fall back to the ordinary scroll. There is no valid prefix left for the repaint to protect, and the close reconstructs from an unknown offset either way. |
| An overlay growing over the shell's startup rows erased them | erased them too | `shell_covered` scrolls them into scrollback first. The exemption that stops an overlay evicting the transcript it covers exists because the close redraws those rows; nothing redraws the shell's, so erasing them loses them outright. |
| Both of those measured the shell's rows by the startup floor, which does not fall as they are banked, so a later repaint or overlay growth scrolled blanks in behind them | banks one blank | `ShellRows` tracks what remains. |

The third is a defect the baseline shares, fixed rather than matched. Its bound
is the same one the lift uses, and for the same reason: the eviction may reach
the shell's rows and no further, or it would bank a transcript row from after
the ones the overlay hides — which is what this whole section exists to stop.

A third round found the last of it. `shell_floor` records *where startup
happened* and never moves, so it kept naming four rows long after the append
band had banked all four; filtering an overlay then left the band full of
blanks, and a lift measured against the floor scrolled four of them into
scrollback behind the real shell output. The baseline banks one blank there, so
the padding defect is older than this work — but amplifying it was not.

What the lift needs is what *remains*, which is `ShellRows`. One rule maintains
it: every scroll of the band takes rows off its top, and the shell's are the
topmost. Overwriting would be the other way a row stops being the shell's, and
seven clamps were written for it before the tests showed none were reachable —
the two places that would overwrite, the repaint growing its run and an overlay
growing over them, both scroll instead, precisely so the rows reach scrollback.
They were deleted rather than kept unexercised.

`run_start` stays as a second bound on both readers. It should never bind: the
shell's rows always sit above the transcript's. It is there so that if
`shell_rows` ever over-states what is left, the mistake is banking a blank row
rather than banking a transcript row out of canonical order.

The campaign is 31 mutations over this arithmetic. Three survive, all of them
one-line applications of the scroll rule at sites — `bank_rows`, the shrink
repair, the lift itself — where no sequence yet makes the difference visible;
the rule is pinned at the other two scroll sites and at both readers. The lift's
is provably redundant, since a lift leaves the run starting exactly where the
shell rows end. They are kept for uniformity and recorded here rather than
claimed as covered.

The campaign earned its place twice over besides: a scripted edit silently
deleted `an_overlay_shrinking_back_does_not_reclaim_rows_it_never_redrew`, and
the only sign was a mutation that had been caught the round before and was not
any more.

`profile_palette_coverage_append_workload` measures the resulting shape: cement
under a shorter palette reaches the band (`covered_payload_bytes > 0`), scrolls
the terminal zero times, and leaves the close with no purge to pay.

### What the property does and does not prove

Cement and the expected visible live rows are matched against one pool of
observed occurrences, each consumed once, so a live row cannot discharge a
cement row's obligation. An overflowing live block is clipped from the top and
still shows its tail, so the expectation is its last `height` rows — treating it
as showing nothing rejected a legitimate rendering, which `oracle_tests` now
pins in both directions.

It drops blank rows on both sides, so it does not establish blank-row
preservation, and order is checked over cement only.

Phases 2 through 5 are the phases this work completes in this plan. It does not
complete the broader conformance or emulator work here. It also completes Phase
2 of `done/RENDER_COORDINATION_STATE_MACHINE.md`; that plan's other phases
landed separately.

Next in this plan: nothing.

## Status

**Complete (2026-10-01).** Phases 1 through 5 are implemented. Phase 6 was
investigated and closed without an adapter; it ruled out Ghostty, Alacritty
and kitty, and initially deferred WezTerm's Lua mux API. The separate
[headless feasibility investigation](WEZTERM_HEADLESS_FEASIBILITY_HANDOFF.md)
subsequently proved isolated startup, physical-row capture, and split-pane
resize at release `20240203-110809-5046fc22`.
`done/RENDER_COORDINATION_STATE_MACHINE.md` is complete too.

Proposed on 2026-09-19 after four rendering defects were fixed on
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
   the caller is the only owner. (Superseded: `pending_resize` and `on_resize`
   were deleted outright by "One reconstruction owner, and what it took" above.
   The driver has no schedule to surrender.)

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
blanking cells. In tmux an erase at the home cell can move visible rows into
scrollback first. The original 10-row probe recorded:

| Cursor when `CSI J` is issued | tmux `history_size` after |
| --- | --- |
| row 0, column 0 | 10 |
| row 1, column 0 | 0 |
| row 0, column 3 | 0 |

That probe did not record the used-row shape. Phase 1 added exact 8×4 fixtures;
both `ClearVisible` and `Clear.FromCursorDown` at home produced:

| Screen before clear | `history_size` | Ordered history |
| --- | ---: | --- |
| untouched | 0 | empty |
| `r0`, `r1`, then unused tail | 2 | `r0`, `r1` |
| `r0` through `r3` | 4 | `r0` through `r3` |
| `r0`, cleared blank row, `r2`, unused tail | 3 | `r0`, blank, `r2` |
| `r0`, `r1`, then row 3 explicitly written as spaces | 4 | `r0`, `r1`, blank, blank |

The explicit-space control matters: tmux retains written blank rows and blanks
inside the used prefix, but does not bank an untouched blank tail. `CSI J` at
row 1, column 0 or row 0, column 3 leaves history unchanged.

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

| | Scroll with `DECSTBM` top = 0 | Scroll with `DECSTBM` top > 0 | `CSI J` at the home cell |
| --- | --- | --- | --- |
| tmux (measured) | pushes to history | **pushes to history** | pushes the whole screen to history |
| `VirtualTerminal` before `0224c1b` | pushes when `top == 0` — correct | discarded — **wrong, see below** | blanked cells — **the defect** |
| `vt100` 0.16.2 | `grid::scroll_up` pushes only `if !scroll_region_active()` | does not push | `erase_all_forward` blanks cells |
| `alacritty_terminal` 0.26.0 | `grid::scroll_up` pushes `if region.start == 0` | does not push | `ClearMode::Below` blanks cells; only `ClearMode::All` pushes |

The `top > 0` column was added after `tmux_terminal_conformance` measured it, and
it is where the model was wrong: tmux banks the row that leaves a region whatever
the region's bounds, and the model banked only from a region starting at row
zero. The original row of this table was not mistaken about its own measurement —
it measured `top = 0`, where every candidate agrees — it was mistaken in reading
that agreement as agreement about the rule. The model now matches tmux; the first
section of this document has the measurements.

Two conclusions, both load-bearing for the phases below.

First, `vt100` — a current dev-dependency — disagrees with tmux on the rule the
whole cement design rests on even at `top = 0`: under `vt100` the scroll-region
eviction would appear to push nothing into history at all. Adopting it as the
oracle would have introduced a worse blind spot than the one it removed. The
hand-rolled model agreed with Alacritty, which is not the same as agreeing with
the terminal Pluto ships into, and the `top > 0` column is what that cost.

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

**Status (2026-09-29):** complete. The recovered final-source workspace run and
final-source scoped checks passed. The 1,024-case UI sweep, 60,000-case
generated preservation sweep, focused tmux matrix and mutation checks passed.
Geometry, history and cursor state are measured; styling and synchronized
presentation timing remain outside this phase's contract.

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
At the start of this phase, the application tests used individual fixed-size
scenarios.

- Drive real application sessions through key routing at heights just below,
  at, and above the overlay's full-height threshold. Derive those cases from
  the fixture's actual layout at each chosen width; include a width that wraps
  the transcript. Retain the measured 10-, 12-, and 14-row regression cases.
- Cross those boundaries with a fitting startup transcript and a dense
  transcript already partly in history. Exercise repeated open/repaint/close
  cycles and apply the appropriate Phase 2 contract at each checkpoint.
- For a shorter overlay, assert unchanged native history and the baseline rows
  left exposed above it. After every quiescent close, assert full content,
  order, multiplicity, placement, and cursor restoration.
- The real application palette's volatile block measures 28 rows at both 80
  and 110 columns, counting the leading transcript separator through the
  composer status row. The selected heights are therefore 10, 12, 14, 27, 28,
  and 29 at each width; 80 columns wraps the fixture's dense transcript.
- Keep the existing single-size tests and their content/order assertions.
- Exit criteria: every selected geometry and history-state branch is reached
  through the application, and failure reports identify the size and scenario.
- Planning allowance: half a day to a day once the comparison helper exists.
  Measure the resulting runtime; the four terminal targets were reported at
  about 31 seconds when this plan was proposed.

**Status (2026-09-29): complete.** The full CLI and workspace gates passed.
The combined command `cargo test -p pluto-cli && cargo test --workspace`
completed successfully, including all doc tests. The CLI resize/reflow target
passed all seven tests in 78.22 seconds; its 14-test conformance target passed
in 11.36 seconds. The workspace resize/reflow target passed all seven tests in
78.31 seconds. Scoped formatting, all-targets bench check, all-targets bench
clippy with warnings denied, and diff checks passed.

**Phase 3 evidence (2026-09-29):** Tall real-app
captures measured the palette block at 28 rows at widths 80 and 110, from the
blank separator through the composer status. The matrix covers heights
10, 12, 14, 27, 28, and 29 at each width. It runs three startup/header cycles
and three dense-transcript cycles at every geometry; startup stays out of
history, while the dense response has native history at every geometry. Width
80 verifies a physical wrapped row. The final-source focused matrix passed in
83.03 seconds. The restoration-defect mutation (overlay restoration predicate
always false) failed on history pollution at 80x10; an independent restore
bound mutation (`shown = min(placeable.len(), area.y - 1)`) failed on the
calibration close by banking the session header. Both mutations were restored
before the final-source run. This phase changes test capture and fixtures only,
so `profile.rs`, `bench.rs`, and the benchmark targets needed no changes.

### Phase 4 — Verify restoration and reconstruction separately

**Status (2026-09-30): complete.** Every operation below has a stated contract
and a terminal test at the boundary where it is observable.

The approval terminal test covers open, selection repaint, and Escape rejection
with structured history, screen, and cursor captures. Its focused pass includes
the final cursor and denial-receipt assertions. A dense baseline reply also
proves that at least one identifiable marker visible before the request remains
covered by the open modal. A forced-false overlay-restoration predicate fails
this assertion because the baseline rows are banked instead. An independent
`shown = min(..., area.y - 1)` mutation duplicates expected history markers.
Both mutations were restored, and `pluto-tui/src/driver.rs` returned to SHA-256
`72d01e021bf86d7bc7f4c3e66f0750ea35477ed5ecb7c8d3f6c8fe7b69536fcc`. The clean
focused terminal test passes in 2.72 seconds.

At a fixed size, capture a settled state, drive the real key path, and compare
the content, history, placement, and cursor required by that operation. Keep
provider responses and other background events controlled so unrelated changes
do not contaminate the comparison.

- **Palette:** opening, filtering, repainting, and Escape are visual operations.
  The native history stays byte-for-byte unchanged while the palette is open,
  and closing it restores the prior visible transcript and composer placement.
  The existing palette cycles exercise the real key path and retain the
  separate, documented tall-block placement behavior.
- **Approval:** Escape is a semantic denial, not a visual inverse. While the
  request is held, Up/Down repaints the selected action without starting more
  provider work; the exposed rows and native history remain unchanged. Escape
  denies host execution, which adds a visible rejection receipt and a tool
  result to the next provider request. Assert that the command did not run, the
  model received the denied result and returned its follow-up, and the prior
  history prefix plus the new output remain ordered with their expected
  multiplicities. The modal has no composer caret: its final full-width border
  leaves the terminal cursor at the end of that border. After the semantic
  follow-up settles, assert an empty composer with the cursor at column four on
  its input row between the box borders; its absolute pane row follows the
  retained transcript and live content.
- **Task panel:** there is no manual expand/collapse input; `update_plan` events
  grow, replace, and clear the list. While a plan is live, its state-band rows
  stay volatile. Any cement displaced as the panel grows reaches native
  history in order, and each later history is an exact prefix extension of the
  earlier one. Clearing the panel is semantic: it cements the last nonempty
  revision as one snapshot, with no superseded task rows or panel chrome. The
  inline viewport follows the content and may move upward as the panel shrinks;
  assert the composer and caret relative to their borders and the retained
  transcript instead of requiring a fixed bottom row.

**Task panel evidence (2026-09-30):** The two-test tmux target passed in 3.48
seconds. The lifecycle fixture drives seed, growth from three pending tasks to
eight, a draft repaint, shrink back to three, and semantic clear through the
real key path. Settled captures require an empty composer and no busy status;
each native-history snapshot preserves the previous history as an exact prefix,
while the live panel heading and task rows stay out of scrollback. Clearing
cements only the final shortened revision, including one `Updated plan` marker,
with no superseded task rows. The inline caret moves up five rows on shrink and
sits three rows after the final snapshot on clear. A `visible_indices` bound
mutation dropped the third initial task, and skipping clear-time cement dropped
`Updated plan`; both were restored.

Resize A -> B -> A separates the preview from the quiet-period reconstruction.
The preview does not purge or replay canonical history: it redraws the live,
status, and caret content at the target size, and leaves the reconstruction
count unchanged. If shrinking the live band invokes shrink repair, previously
visible cement that no longer fits is appended to native scrollback. The
preview history contract is append-only: preserve the prior history prefix, and
make any new history rows exactly the ordered prefix of pre-preview visible
cement displaced by the shrink; volatile rows never enter history. Renderer
tests can check preview accounting and quiet-period coordination, while a real
tmux pane is needed to verify native history and the settled terminal frame.
`VirtualTerminal::resize` uses clip/pad semantics and cannot certify real
terminal reflow. The later A -> B -> A case must assert the final geometry,
retained transcript suffix, and composer placement after the settled
`render_reflow_with_emission` path.

The replay cap applies to physical transcript rows after the session header.
In the configured-cap fixture (`resize_reflow_max_rows = 3`), the A -> B -> A
result is the newest three physical content rows, preserving the repeated tail
row twice; the initial header remains once outside that suffix, and older
content rows are absent. A second fixture with the cap set above the fixture's
own row count covers replay below the cap. Keep both bounds explicit rather
than counting the header as one of the retained content rows.

**Resize evidence (2026-09-30):** `resize_a_to_b_to_a_replays_the_configured_physical_tail`
drives 80x12 -> 56x10 -> 80x12 at a cap of three and asserts the retained tail,
the absence of every older row and of the submitted prompt, one session header,
and the composer placement and caret at each geometry. At the narrow width it
also asserts that the clipped first physical row of the wrapped item is not
what the cap retained.
`resize_a_to_b_to_a_below_the_replay_cap_restores_native_history` runs the same
geometries at a cap of twelve against an eleven-row tail and requires the
returned state to equal the initial one exactly — native history, visible
placement, and cursor.

A theme change uses the same capped reconstruction path as resize: the header
remains outside the cap, retained transcript rows are the newest physical
suffix, and only their colors change. Switching back must restore the original
colors without changing that content or its order. The resize scenario measures
the shared replay-cap behavior; the theme case verifies the style change and
restoration across the same reconstruction path.

**Theme evidence (2026-09-30):** `theme_switch_a_to_b_to_a_repaints_cemented_native_history`
runs at 100x14, the tallest pane that still banks the prompt echo — taller, and
native history is empty, so nothing there distinguishes a repaint of scrollback
from a repaint of the visible rows. Native history is captured with escapes at
each step and must carry theme A's prompt color, then only theme B's, then only
theme A's again. The reconstruction also re-anchors the live block to the pane
bottom, which moves one cemented row out of native history: the settled
pre-switch frame leaves the pane's last row unused. The comparison is therefore
over the ordered transcript rows above the composer, which that re-anchoring
does not change, plus the exact post-reconstruction composer placement and the
requirement that the switch-back state equal the theme-B state exactly. Both
reconstructions, so that last comparison is not weakened by the re-anchor.

Two mutations were drawn for it. Dropping `schedule_immediate_reflow` from
`ActiveRenderer::set_theme` left native history painted in theme A and failed
the escape-aware history check. Starting the purge replay at physical row one
instead of row zero failed the history-prefix check. A third, changing
`purging && scrolled.len() < area.y` to `<=`, survived every gate and is
equivalent: at the boundary both branches compute row zero. All were restored.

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

**Initial closure (2026-10-01): investigated, no adapter written, and one
candidate left open.** The limit is recorded under "Single-emulator limit" in
`pluto-tui/AGENTS.md`, and `VirtualTerminal`'s doc comment points at it.

A candidate has to do three things: run with no display, read ordered
scrollback separately from the visible grid, and report the cursor. The last
one is not optional — half of Phase 4's restoration contracts assert caret
placement, and an emulator that cannot report it can only re-check the
assertions tmux already covers.

| Candidate | Headless | Ordered scrollback | Cursor | Verdict |
| --- | --- | --- | --- | --- |
| tmux 3.6b | yes | `capture-pane -S` with `#{history_size}` | yes | the gate |
| Ghostty 1.3.1 | n/a | no action reads a pane's text | no | ruled out |
| Alacritty 0.16.1 | n/a | IPC is window and config only | no | ruled out |
| kitty | **no** — requires OpenGL 3.3 | `@ get-text --extent=all` | `--add-cursor` | ruled out |
| WezTerm `20240203-110809-5046fc22` | `wezterm-mux-server` | Lua `get_lines_as_escapes`, stable row split | Lua cursor; CLI JSON also reports it | **headless feasibility proved in separate follow-up** |

Ghostty and Alacritty were checked by running them; kitty from published
references. WezTerm was subsequently measured by the separate follow-up.

**Correction (2026-10-01).** The first version of this section ruled WezTerm
out, on the grounds that nothing in `wezterm cli list --format json` reports
the cursor. That checked the CLI and treated it as the whole API. WezTerm's
Lua mux API supplies every field `TmuxAppState` carries:
`pane:get_dimensions()` returns `cols`, `viewport_rows`, `scrollback_rows`,
`physical_top` and `scrollback_top` — enough to split history from the
visible grid as `#{history_size}` does — and `pane:get_cursor_position()`
returns `x`, `y`, `shape` and `visibility`. The stated blocker was wrong.

At that closure, the deferred questions were whether
`mux-startup` fires under `wezterm-mux-server`, whether a headless pane can
be given an exact rows × cols geometry, and whether it can be resized
A -> B -> A. `adjust-pane-size` takes a delta rather than a size, which is
the reason to doubt the last two. None of that was investigated, so this
plan initially closed with the question open rather than answered.

**Follow-up (2026-10-01).** The separate
[feasibility investigation](WEZTERM_HEADLESS_FEASIBILITY_HANDOFF.md)
proved those capabilities with retained raw observations. The selected binary
also exposes cursor fields in CLI JSON, so the earlier CLI claim itself was
incorrect. Lua `get_lines_as_text` loses positional blanks; the experiment
uses physical escape captures instead. This follow-up does not reopen Phase 6
or add a second emulator to the normal gates.

Replacing the model with a terminal crate is separately ruled out above: both
`vt100` and `alacritty_terminal` disagree with tmux on the scroll-region rule
the cement design rests on, and all three share the `CSI J` blind spot.

The remaining check is manual and not a gate: record the byte stream with
`script(1)` and replay it into a GUI emulator at release time, looking at the
two behaviours in the table above.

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
