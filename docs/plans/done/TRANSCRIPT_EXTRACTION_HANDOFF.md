# Handoff — extracting `Transcript` from `Screen`

## Status

Shipped, in five commits on `ref/transcript-extraction` (`a013eed`, `2211538`,
`b70905f`, `46da9ee`, `ea32be5`). `ui::transcript::Transcript` owns eleven
private fields and 38 methods; `Screen` went from 42 fields to 32, and
`screen/agent.rs` from 513 lines to 274. Both open questions were answered
yes: `activity_detail` moved in, and the four-step sequencing held.

The four steps planned below were not enough. They left the fields
`pub(super)`, with `Screen` reaching through them 53 times — 32 of those
writes — so the boundary held against the rest of the crate but not against
`Screen`, which is where the invariants get broken. A fifth commit moved the
streaming transitions in (`push_text`, `push_reasoning`, `open_batch`,
`on_tool_started`, `on_tool_result`, `live_tool_rows`) plus `workspace_root`,
and replaced the bare `live` assignments with `replace_live`,
`cement_and_replace_live`, `settle_and_cement` and `end_turn`. Plan for that
step from the start next time: "move the fields, then move the methods" reads
as complete and is not.

Where the survey below was wrong, measured against the shipped result:

- **The coupling was overstated.** Classifying methods by *direct* field access
  reports thirteen mixed. Classifying by transitive closure — a method that only
  calls other transcript-only methods is itself transcript-only — moves
  seventeen methods wholly inside `Transcript` and leaves fourteen on `Screen`.
  The fourteen depend on exactly `busy`, `modals`, `mark_busy`,
  `workspace_root` and the composer fields, as predicted. Step 3 did not
  resist; the stop-after-step-2 escape hatch was not needed.
- **`.running` had 3 external sites, not 7.** The other four were
  `Turn::text(…).running(…)` in `mock_headless.rs`, an unrelated builder.
- **The cluster is ten fields, not eight.** `next_tool_seq` sits alongside
  `next_cement_id`.
- **Every external write was test, bench or profiler setup.** Production code
  outside `screen.rs` only ever read the transcript, which is why `cemented()`
  could ship as `&[CementedItem]` with no production mutator at all.

Two findings from the mutation testing in step 3, both closed afterwards in
`ca297a0`:

- Removing the `railed` re-render guard fails the sweep but passes **all 27
  regression seeds**. The seeds do not cover the defect that set exists to
  prevent.
- Stopping `next_cement_id` from advancing passes the sweep **and** all 27
  seeds; only `expansion_uses_normal_cement_ids` catches it. Neither guard
  constrains cement-id uniqueness, though `expanded_items` is keyed by that id
  — so a duplicate id would let one `/expand` target two items.

The first is now guarded by the named seed
`a_result_after_a_text_chunk_cemented_its_rail_renders_once`, the second by
sweep property (8); each was verified to fail against the mutation it was
written for.

Also worth correcting in `AGENTS.md`: a proptest failure here writes
`pluto-cli/proptest-regressions/ui/repaint_invariants.txt`, not the
`ui/mod.txt` that file names.

What follows is the original survey, kept as written.

## Why

`pluto-cli/src/ui/screen.rs` is 2810 production lines with 42 fields on one
struct. It is the largest remaining structural item in `ui/`, and the last one
identified by the sweep that produced commits `932fbab`..`bd8f3d4`.

The precedent is `ModalStack` (`932fbab`): three fields (`approval`, `overlay`,
plus the precedence between them) came out of `Screen` into `ui::modal`, and
doing so fixed a shipped bug — the renderer and the key router disagreed about
which modal was in front. That extraction worked because the three fields had
one job. This one is bigger and the seam is less clean; read "Where the boundary
actually is" before assuming it will go the same way.

## Decisions already taken

| Question | Answer |
|---|---|
| Which cluster first | `transcript` |
| Shape | **Real extraction** — call sites move, not `Screen` delegating |
| Branch | Its own, off `master` (not folded into `ref/command_registry`) |

Two questions were raised and **not** answered; they block step 3 below.

1. **Does `activity_detail` move into `Transcript`?** See "The `activity_detail`
   question" — this is the decision that determines whether the extraction is
   structural or cosmetic.
2. **Sequencing**: is the four-step order below acceptable, or is one large
   change preferred?

## The cluster

Eight fields on `Screen`, with their declared visibility:

```
pub        live: LiveContent                  the in-progress region
pub(crate) cemented: Vec<CementedItem>        scrollback, append-once
pub(crate) running: Vec<RunningTool>          dispatched, unresolved
pub(crate) railed: HashSet<String>            call ids already given a row
           batch: Option<HashSet<String>>     ids of the open batch
           settled: Vec<SettledTool>          resolved, awaiting flush
           next_cement_id: u64
           expanded_items: HashSet<u64>       clipped items with a companion
```

`railed`, `batch`, `settled`, `next_cement_id` and `expanded_items` are already
private and have **zero** external readers. `live`, `cemented` and `running` are
the exposed surface.

## Blast radius (measured, not estimated)

Direct field accesses, counted with `rg '\.<field>\b'` over `pluto-cli/src`,
`pluto-cli/benches` and `pluto-cli/tests`. "Internal" means inside
`src/ui/screen.rs` or `src/ui/screen/`.

| field | internal | external | external files |
|---|---:|---:|---|
| `.cemented` | 117 | **69** | `bench.rs`, `dispatch.rs`, `frame.rs`, `view/history.rs`, `view/layout.rs`, `view/tests.rs`, `regression_seeds.rs`, `state.rs`, `test_utils.rs`, `components/transcript.rs` |
| `.live` | 53 | 7 | `view/history.rs`, `state.rs`, `view/tests.rs`, `components/transcript.rs` |
| `.running` | 11 | 7 | `view/history.rs`, `mock_headless.rs`, `regression_seeds.rs`, `test_utils.rs` |
| `.railed` / `.batch` / `.settled` / `.next_cement_id` / `.expanded_items` | 28 | 0 | — |
| `.activity_detail` | 16 | 21 | `bench.rs`, `runtime/effects.rs`, `runtime/event_loop.rs`, `profile.rs`, `regression_seeds.rs`, … |

**`.cemented` is the whole migration.** 69 external sites is the number that
decides sequencing; the rest are noise by comparison.

## Where the boundary actually is

Methods in `impl Screen`, classified by which field clusters they touch:

```
                    transcript-only    mixed    other-only    no fields
screen.rs                  9              3          91           21
screen/agent.rs            6             10           4            4
```

The thirteen **mixed** methods are the design problem. They fall into three
groups:

**`live` ↔ `activity_detail`** — `on_text_chunk`, `on_reasoning_chunk`,
`on_event`, `settle_live`, `on_tool_started`, `on_tool_result`. Each branches on
compact-vs-verbose to decide what `live` becomes.

**`live` ↔ `busy`** — `begin_cancel`, `submit_input`, `on_prompt_turn_complete`,
`on_prompt_turn_cancelled`, `on_error`. The live region and turn state change
together at every turn boundary.

**`live` ↔ `modals`** — `clear_pending_approval`, `confirm_approval`, and the
three turn-enders above. An approval resolving cements the partial answer it
interrupted; see the comment at `screen/agent.rs:136`, which records that
overwriting `live` there once discarded a streamed answer outright.

> **Correction to an earlier claim.** The design doc that opened this work
> asserted "the transcript's cement invariants share no field with the modal
> stack." That is false: `clear_pending_approval` and `confirm_approval` write
> `live` directly. Do not plan against the original claim.

## The `activity_detail` question

Moving `activity_detail` into `Transcript` removes six of the thirteen
couplings, because it is a *rendering policy the transcript applies*, not a
neighbouring setting. Leaving it out means six methods reach across the new
boundary on every streamed chunk, which makes the split cosmetic.

Cost of moving it: 21 external sites, and it is written by `/activity` through
`runtime/effects.rs` and read by the profilers and benches. It is plain data
(`ActivityDetail` is `Copy`), so the migration is mechanical.

**Recommendation: move it.** If the answer is no, reconsider whether to do the
extraction at all rather than doing a version of it that leaves the coupling in
place.

`busy` and `modals` should **not** move. Those couplings become explicit calls
on `Screen` — `self.transcript.cement_live()` next to `self.busy = …` — which
is normal composition and arguably an improvement, since the coupling stops
being implicit in a shared `self`.

## Proposed sequencing

Four commits, each compiling and fully green. Step 1 is the expensive one and
carries no design risk, which is the point of doing it first.

1. **Make the three exposed fields private behind accessors on `Screen`**, while
   `Screen` still owns them. Migrate all 83 external sites (`cemented` 69,
   `live` 7, `running` 7). Purely mechanical; no behavior change; reviewable as
   a rename.
2. **Introduce `ui::transcript::Transcript`** holding the eight fields (plus
   `activity_detail` if that question is answered yes). `Screen` gains a
   `transcript: Transcript` field. The step-1 accessors forward to it, so
   nothing outside `screen.rs` changes.
3. **Move the transcript-only methods** (15 of them, listed by the survey
   command below) onto `Transcript`. The thirteen mixed methods stay on `Screen`
   and call through.
4. **Push call sites through `screen.transcript()`** where it reads better than
   the forwarding accessor, and delete the accessors that no longer earn their
   place.

Steps 1–2 are reversible in isolation. Step 3 is where the design either holds
or does not; if the mixed methods resist, stop there — steps 1–2 are still a net
improvement and leave the tree in a coherent state.

## Gates

Per step, not at the end. From `AGENTS.md`, plus what this particular change
touches:

- `cargo test -p pluto-cli` (11 binaries) and
  `cargo test -p pluto-tui --all-features --all-targets`.
- `PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants` — **required
  after every step**. The sweep exists for exactly the invariants being moved:
  scrollback is append-only, the emission watermark never rewinds, and only
  cement reaches scrollback. Three of its properties each correspond to a bug
  that shipped while it was absent.
- `cargo test -p pluto-cli --lib regression_seeds` — 27 named seeds over the
  same invariants. If a seed fails, the extraction changed behavior; do not
  update the seed.
- `cargo insta review` — a *content* change in any transcript golden means the
  extraction was not behavior-preserving. Expect none.
- `cargo test -p pluto-cli --test tmux_interrupts` for any step touching
  cancellation or turn boundaries (`begin_cancel`, the turn-enders).
- `cargo check -p pluto-cli --all-targets`, `cargo clippy -p pluto-cli
  -p pluto-tui --all-targets -- -D warnings`, `cargo fmt --check`.
- `rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src`
  must stay empty.
- **Profiling gate**: `ui/profile.rs` and `ui/bench.rs` both read
  `.cemented` and `.activity_detail` directly and will need step 1's accessors.
  State the outcome in the PR either way.

### Mutations to verify the tests can still fail

Per `AGENTS.md`, and drawn from the code rather than from known bugs:

- Make `cement_live` append to `cemented` twice → append-only property fails.
- Let a call id into `railed` more than once → the double-render defect the
  set exists to prevent.
- Drop the `batch` guard so a lone call cements immediately → dispatch-order
  reordering.

If any of those passes, the sweep is not covering what it claims and that is a
finding in its own right.

## Reproducing the survey

The numbers above came from these; re-run them before trusting anything here,
since the tree will have moved.

```
# blast radius per field
rg -n '\.cemented\b' --type rust pluto-cli/src pluto-cli/benches pluto-cli/tests

# method classification (transcript-only / mixed / other-only)
# see the script in the handoff conversation; it splits `impl Screen` on
# `fn ` boundaries and tests each body for `self.<field>` against the two sets
```

## What is explicitly out of scope

- The `composer` cluster (`input`, `pending_steers`, `steer_notice`, `palette`,
  `command_error`). It holds the "palette open iff input starts with `/`"
  invariant that `ui/components/mod.rs` cites as the reason state is centralized
  at all. Extracting it argues against the documented design and should not be
  done as a follow-on without revisiting that rationale.
- The `session` cluster. Safe but low value — mostly plain display fields.
- Any change to `pluto-tui`. The boundary is clean; keep it that way.
