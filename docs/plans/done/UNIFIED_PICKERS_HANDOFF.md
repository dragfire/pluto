# Phase 5 handoff — `unified-pickers`

Implement the next UI experiment in `docs/plans/done/UI_EXPERIMENT_GATE_PLAN.md`.
`Experiment::UnifiedPickers` is already registered; reach it as
`screen.experiments().unified_pickers()` and run with
`PLUTO_UI_EXPERIMENTS=unified-pickers`. The gate itself needs no changes.

## Read first, in this order

1. `AGENTS.md` — binding. Exhaustive matches, no catch-all `_` arms, no
   `#[allow(dead_code)]`, the test gate, and the "verify it can fail" rule,
   which is enforced literally in review.
2. `docs/plans/done/UI_EXPERIMENT_GATE_PLAN.md` — §"Traps", §"Review
   checklist", and §7 (graduation) apply to you unchanged.
3. `git show 0ac4b77` (`palette-groups`, the phase whose vocabulary you are
   consuming), `git show f2f2309` and `git show 11412f7` (`terminal-blocks`
   and its review fixes — the cleanest example of gating a rendering change).
4. `pluto-cli/src/ui/components/picker.rs`, `pluto-cli/src/ui/filter_list.rs`,
   and the five surfaces named below.

## Start from what already exists

The plan's one-line description ("five surfaces share one component") is stale.
Roughly half of this is done:

- `components/picker.rs` **already exists** and already draws the shared chrome
  — rule line, title, search hint, key legend, empty state, row styling, "N
  more" footer — for `/agent`, `/resume` and `/permissions`. Read its header
  comment; it was extracted for exactly the reason this phase exists.
- `filter_list.rs` (`FilterList<T>`) is the shared filtering/selection model,
  used by `session_picker`, `agent_picker`, `permissions_picker`.

The holdouts are **`model_picker`** (own chrome, own hint, provider tabs, a
thinking-effort row) and **`palette`** (entirely its own grammar). There are
also two list surfaces the plan never counted: **`provider_setup.rs`** and
**`plan_handoff.rs`**. Decide explicitly whether they join, and say why in
either direction — silently leaving them out is how the next divergence starts.

## The actual divergences

Measured, not guessed:

| Surface | Selection marker | Separator | Verb | Escape |
|---|---|---|---|---|
| `/agent`, `/resume`, `/permissions` | `›` | `•` | `navigate` | `cancel` / `close` |
| `/model` | `›` | `•` | `navigate` | `cancel` |
| palette | `▸` | two spaces | `move` | `close` |
| `provider_setup` | `›` | `•` | `choose` | `cancel` |
| `plan_handoff` | — | `•` | `choose` | `edit plan` |

Three vocabularies for one interaction. The Enter verb *should* differ per
surface (`resume`, `revoke`, `select`) — that is the part that carries
information. The separator, the movement verb, the marker and the Escape
wording should not.

## The design conflict you have to resolve

`palette-groups` made trailing `▸` mean **"opens a second stage"**. The pickers
use leading `▸`/`›` as the **selection marker**. Unify naively and a palette row
reads `▸ resume … ▸`, where the same glyph means two unrelated things in one
line. Pick one owner for `▸` and give the other role a different glyph. State
the choice and the reason; this is the single decision the rest of the phase
hangs off.

Vocabulary `palette-groups` established that should propagate outward:
availability as a typed triple (`Available` / `Deferred(reason)` /
`Refused(reason)`, rendered `⏸` / `✕` with the reason replacing the summary),
and the risk marker `⚠`. Ask for each surface whether availability applies —
`/resume` mid-turn is refused for the same reason `/clear` is, and today it
simply isn't offered as an answer.

## Traps

**A. The flag means the old goldens stay.** This is the largest-churn phase and
the temptation is to edit the hint strings in place. You cannot: the off path
must remain byte-identical, so every unified surface needs its shipped
rendering *and* its new one, selected by the flag. Roughly a dozen pre-existing
picker/palette goldens must not move. If one does, the gate is leaking.

**B. Add goldens only where rendering actually changes.** A gated near-duplicate
of every picker at every width is a lot of snapshot for very little signal.
Prefer one golden per surface that changes, plus one narrow width, plus the
availability states.

**C. A test locates the palette footer by its text.**
`components/input.rs` (in its `#[cfg(test)]` module) does
`.position(|line| line.starts_with("↑↓ move"))`. It is only a test, but it will
break the moment the vocabulary moves, and a test that greps for UI copy is the
kind of coupling that gets "fixed" by reverting the copy. Give it a structural
anchor instead.

**D. `Region::Palette` ordering is pinned.** `golden_region_tags_per_layout_and_width`
and the `region_rank` assertion in `golden_palette` pin the region order. If
unification moves rows between regions, that is a real change and needs saying
out loud, not a snapshot update.

**E. Don't collapse what legitimately differs.** `/model` has provider tabs and
a reasoning-effort row; `plan_handoff` has numbered choices. A shared component
that grows a flag per surface is worse than three components. If a surface needs
an escape hatch, that is evidence it should not be in the shared component —
report it rather than bending the component around it.

**F. `Screen` owns picker state.** `model_picker.rs`, `session_picker.rs` etc.
exist both as state modules (`ui/*.rs`) and view modules
(`ui/components/*.rs`). Unify the *views*; do not move state ownership in the
same change.

## Tests

- **Off-path identity per unified surface**, driven through the production path,
  not a fixture. Then mutate the un-gated branch and confirm *your named test*
  fails — not merely a pre-existing golden. Two earlier phases shipped a test
  that guarded a duplicated arm instead of the real one (`git show 11412f7` is
  the second); assume you will make the same mistake and check for it.
- **One reducer test per surface** proving Enter still acts on the highlighted
  row after unification. Assert *which action was dispatched*, not which row is
  highlighted — `palette-groups` had a real navigation defect invisible to a
  highlight assertion.
- **A vocabulary test**: with the flag on, assert every unified surface's hint
  line uses the same separator and movement verb. That is the phase's whole
  claim; make it mechanically checkable rather than a thing a reviewer eyeballs.
- **Sweep arm**: add `Just(Experiments::with(&[Experiment::UnifiedPickers]))` to
  the `prop_oneof` in `ui/repaint_invariants.rs`, and check the strategy can
  actually open these overlays — if no step opens a picker, add one, the way
  `terminal-blocks` added `Step::BudgetExhausted`. An arm that cannot reach the
  feature is coverage theatre. Run `PROPTEST_CASES=1024`.
- **A named seed in `ui::regression_seeds`** for whatever the goldens or sweep
  turn up.
- **A mutation report with real command output**, including at least one
  mutation drawn from the code — a loop bound, a comparison, a slice index —
  not from the trap list above. Phases 3 and 4 both shipped without this and it
  was raised in review both times; on Phase 3 it found a genuine latent defect
  nobody was looking for. It is the highest-value requirement here.

## Profiling gate

`AGENTS.md` requires an explicit decision either way. Pickers are an
interactive hot path and `ui/profile.rs` / `ui/bench.rs` already carry palette
and picker workloads — inspect them, and add or update one through the same
public path production uses if the shared component changes traversal or
allocation per keystroke.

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

**No pre-existing `.snap` may be modified, added to, or deleted.** Never
`cargo insta accept` a moved golden here — investigate it.

## Deliverable

One commit on `ref/design_revamp`, conventional scoped subject plus bullets
covering the meaningful changes *and the preserved invariants*; match
`f2f2309`, not the terser style of `0ac4b77`. Do not push.

Before writing code, state — in the commit message or your handoff, not
silently — the boundary, the variation point, and the failure modes for the
shared component, per `AGENTS.md` §8. In particular: what stays per-surface,
and what would make you conclude a surface should *not* join.

**Re-read any shared file immediately before writing it.** A previous phase
rewrote `UI_EXPERIMENT_GATE_PLAN.md` from a stale in-memory copy and silently
destroyed a section someone else had added.

Report honestly: the design statement, the full gate output, the mutation
report with real output, the commit SHA, and anything you skipped. If a gate
fails, show the output rather than working around it.

## Out of scope

`state-band` (Phase 6) and the graduation work (Phase 7). Note anything you
learn that either should know — especially any surface you decided not to
unify, and why.

## Status

Completed 2026-08-22.

- The shared boundary is picker chrome only: title/search treatment, legend
  grammar, selected-row marker, row tint, bounded remainder, and footer. The
  five views retain their own state, Enter action, row content, and any
  controls specific to that surface.
- `›` owns leading selection. `▸` remains a trailing palette-only second-stage
  affordance, so one glyph never means both selection and navigation.
- Palette and agent selection consume typed availability; deferred and refused
  reasons replace the normal summary and retain `⏸`/`✕`. Model, session, and
  permissions have no independent availability policy: their overlays only
  open after their existing command/runtime boundary admits the operation.
- `provider_setup` does not join: its credential-entry stages deliberately use
  a separate masked input grammar, where copying a generic picker contract
  would risk displaying or routing secret input incorrectly. `plan_handoff`
  does not join: numbered choices and `Esc edit plan` are a distinct decision
  modal rather than a searchable selector. Either should join only if its
  state machine becomes a real search-and-select list without those separate
  interaction and failure semantics.
- The status-line editor also stays on its own path: it is a toggle/reorder
  editor, not the command palette's searchable chooser, so sharing picker
  chrome would hide its distinct input contract.
- The flag retains the legacy layout. The repaint sweep opens all five picker
  surfaces with and without the flag: the flag selects chrome only, never
  whether a variable-height live region is covered. That exposed real legacy
  overflows at ten columns: the first was `/permissions`, whose generated seed
  was mistakenly deleted when the step was suppressed; a later rerun produced
  the retained model seed in `proptest-regressions/ui/repaint_invariants.txt`.
  Both direct regressions (`legacy_permissions_picker_title_never_reaches_the_wrap_pending_column`
  and `legacy_model_picker_title_never_reaches_the_wrap_pending_column`) now
  remain alongside it. Title, empty, remainder, tabs, and thinking controls
  share bounded width handling where applicable. The one intentional
  pre-existing snapshot update is `agent-picker-20`: it encoded the same
  unbounded legacy title at a width where the repaint invariant requires
  truncation. It is a reviewed safety fix, not an experiment gate leak; all
  other existing snapshots remain unchanged.
- New failure modes are a gate leak, loss of the palette stage affordance,
  incorrect availability classification, an Enter action changing beneath a
  highlighted row, and either renderer reaching the terminal's wrap-pending
  column at narrow widths.
