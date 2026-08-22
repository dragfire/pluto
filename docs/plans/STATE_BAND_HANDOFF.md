# Phase 6 handoff — `state-band`

Implement the last experiment in `docs/plans/done/UI_EXPERIMENT_GATE_PLAN.md`.
`Experiment::StateBand` is already registered; reach it as
`screen.experiments().state_band()` and run with
`PLUTO_UI_EXPERIMENTS=state-band`. The gate needs no changes.

This is the highest-risk phase in the plan. Read the whole document before
editing anything.

## Read first, in this order

1. `AGENTS.md` — binding. In particular the `ui::repaint_invariants` section:
   the sweep's five properties, and the note that the over-tall-block property
   had to be written twice because the first version passed against a
   deliberately reintroduced defect.
2. `docs/plans/done/UI_EXPERIMENT_GATE_PLAN.md` — §"Traps", §"Review
   checklist", and **§7.2 and §7.5, which classify this flag**.
3. `pluto-cli/src/ui/view/layout.rs` — all of `layout_impl`. You are adding a
   region view to it, and the `cement_live` decision at its end is the thing
   most likely to bite you.
4. `git show 875fd7f` (`unified-pickers`) for the sweep pattern, and
   `git show f2f2309`/`11412f7` (`terminal-blocks`) for the cleanest gating.
5. The design study, Direction B ("Spine"):
   https://claude.ai/code/artifact/0df529ee-59a2-49fc-82b1-dccdf72f4013

## The classification constrains the design

`state-band` was classified **Default** on 2026-08-22, before implementation
(§7.5). That is not a formality — it removes the escape hatch:

- The band **replaces** the inline turn rail rather than sitting beside it, so
  Phase 7 deletes the rail's live rendering at graduation instead of keeping
  both behind a switch.
- There is therefore no fallback layout. **"The user can switch back to the
  rail" is not available as an answer** to any narrow-terminal or
  short-terminal problem. The band must answer for those itself.

The cost being accepted, from the design study: 3–9 live-tail rows against the
rail's 1–3, and degradation rather than parity at 20 columns. On a 24-row
terminal a long approval band plus a composer is most of the screen. That is
your problem to solve, not to document.

## Contract

One persistent band directly above the composer. Row one is the state line —
glyph, state name, subject, elapsed. Row two is the actionable affordance for
that exact state. The transcript below becomes pure history: no spinners, no
live rows, no rail.

| FSM state | Band says | Affordance row |
|---|---|---|
| `Idle` | nothing — band absent | — |
| `AwaitingLlm::Connecting` | `◇ contacting <provider> · <model> · 1.8s` | `no tokens yet · esc cancels` |
| `AwaitingLlm::Reasoning` | reasoning, with its own clock | `esc cancels` |
| `AwaitingLlm::Streaming` | `writing` | `esc cancels` |
| `ExecutingTools` | `◇ 2 of 5 running` | `esc aborts, results already in are kept` |
| `AwaitingApproval` | `◆ HELD · N calls need approval` | the numbered choices |
| `Faulted` / budget stop | the terminal block | its recovery row |

Reserve violet for `AwaitingApproval` so "Pluto is blocked on a human" reads
pre-attentively, without reading a word.

## Traps — read before designing

**A. `cement_live` is the one that will hurt.** At the end of `layout_impl`:

```rust
let cement_live = !overlay_visible && has_live && live_height > term_height.max(1) as usize;
```

When the live frame is taller than the viewport, live rows are **promoted into
scrollback**. A state band is always present and variable-height, so it pushes
`live_height` up on every frame — and a band row that gets cemented is a
transient status line turned into permanent history. The sweep's
"only cement reaches scrollback" and "append-only" properties exist for exactly
this, and `AGENTS.md` records that the over-tall-block property passed against a
reintroduced defect the first time it was written. Decide explicitly what
happens when band + composer exceed the terminal, and prove it — the band
should shrink, not leak.

**B. Which `Region` does the band occupy?** `Region` is defined in
`pluto-tui/src/render.rs` — **framework**, not application. The order
`Cement < Live < Palette < InputChrome/Content < Status` is pinned by
`golden_region_tags_per_layout_and_width` and the `region_rank` assertion in
`golden_palette`. Adding a `Region::StateBand` variant is a framework change;
reusing `Region::Live` is not, but then the band and transcript live content
share a tag. Pick one, state why, and check the boundary rule still holds:
`rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src` must
stay empty. A framework variant is defensible — `Region` is layout structure,
not Pluto policy — but it is a decision to make out loud.

**C. Two shipped experiments already own the live region.** `phased-llm-live`
renders connecting/reasoning/streaming there; `terminal-blocks` renders the
budget and fault blocks there. The band claims the same real estate. Define the
combination behavior and test it: the sweep deliberately runs one arm per flag,
so combinations are **not** swept and a targeted test is the only coverage they
will get. At minimum assert that `state-band + phased-llm-live` does not render
the phase twice, and that `state-band + terminal-blocks` does not render a
terminal block both in the band and in the transcript.

**D. Approval already owns the live tail.** `layout_impl` has one precedence
chain shared with `UiState::reduce_key`, and its comment records that deciding
this twice is what let the renderer and key router disagree. The band must not
introduce a second precedence decision. If the band renders approvals, it does
so *through* that chain, not beside it.

**E. Zen still needs the state row.** §"Zen layout" in the design study: a
distraction-free mode that hides whether the agent is running is not
distraction-free, it is uninformative. Zen keeps one row.

**F. The sweep step must not be gated.** `unified-pickers` initially gated its
`OpenPicker` step behind the flag; ungating it immediately found a real
wrap-pending-column defect on the *legacy* path that had shipped long ago. The
principle, now written in `test_utils.rs`: **the experiment selects the
renderer, not whether the state exists.** Do not re-gate.

## Tests

- **Off-path identity**, driven through the production path, then mutate the
  un-gated branch and confirm *your named test* fails — not merely a
  pre-existing golden. Three phases in a row have needed this checked; two of
  them initially guarded a duplicated arm instead of the real one.
- **Height tests are the point of this phase.** Assert directly that no frame's
  live tail exceeds the terminal height, at 24 rows and at 10, for: a long
  approval band, an executing batch, and a faulted block — each with the
  composer present. Assert *no band row ever carries a `cement_id`*.
- **New goldens only**: `state-band-connecting-80`, `state-band-executing-80`,
  `state-band-approval-80`, `state-band-approval-24rows`,
  `state-band-Zen-40`, `state-band-20`.
- **Sweep arm**: add `Just(Experiments::with(&[Experiment::StateBand]))` to the
  `prop_oneof` in `ui/repaint_invariants.rs`. The sweep already varies height
  from 4 rows; that is your over-tall coverage and it is not optional here.
  Run `PROPTEST_CASES=1024`. **If it produces
  `pluto-cli/proptest-regressions/ui/repaint_invariants.txt`, commit it if it
  records a real defect and say so — do not delete a seed to get a green run.**
- **A named seed in `ui::regression_seeds`** for anything the sweep finds. The
  seed records what is guarded; the sweep records how it was found; keep both.
- **A mutation report with real command output**, including at least one
  mutation drawn from the code rather than from this list. Phases 3, 4 and 5
  all shipped without one and it was raised in review each time. On this phase
  the highest-value mutation is against the height/shrink arithmetic — mutate
  the bound, not the behavior you already know is right.

## Profiling gate

Explicit decision required either way. The band renders on every busy tick, so
this almost certainly changes repaint volume — inspect `ui/profile.rs` and
`ui/bench.rs` and add a workload through the same public path production uses.

## Acceptance

```
cargo test -p pluto-cli
cargo test -p pluto-tui --all-features --all-targets
cargo test -p pluto-cli --test mock_headless
PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants
cargo check -p pluto-cli --all-targets
cargo check -p pluto-tui --all-targets
cargo clippy -p pluto-cli -p pluto-tui --all-targets -- -D warnings
cargo fmt --check
rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src   # no matches
rg -n 'PLUTO_UI_EXPERIMENTS' pluto-cli/src                                  # still exactly one hit
```

**No pre-existing `.snap` may move** — with one exception, and only one: if the
sweep finds a real defect on the shipped path, fixing it may legitimately move
a golden. That happened in Phase 5 and was correct. Say so explicitly in the
commit message; never `cargo insta accept` a moved golden without knowing which
case you are in.

## Deliverable

One commit on `ref/design_revamp`, conventional scoped subject plus bullets
covering the meaningful changes **and the preserved invariants**; match
`f2f2309`. Do not push.

Before writing code, state — in the commit message or your handoff, not
silently — the boundary, the variation point, and the failure modes, per
`AGENTS.md` §8. Specifically: which `Region` the band uses and why, what
happens when the band cannot fit, and how it combines with the two shipped
experiments that already render into the live region.

**Re-read any shared file immediately before writing it.** A previous phase
rewrote `UI_EXPERIMENT_GATE_PLAN.md` from a stale in-memory copy and silently
destroyed a section someone else had added.

Report honestly: the design statement, the full gate output, the mutation
report with real output, the commit SHA, and anything you skipped. If a gate
fails, show the output rather than working around it.

## Out of scope

Phase 7 (graduation and retirement). But note for it: because this flag is
classified Default, its graduation **deletes** the inline rail's live rendering
rather than promoting a switch. Leave the rail intact and gated here; flag
anything you find that would make that deletion harder than it looks.
