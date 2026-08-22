# Phase 6 handoff — `state-band`

## Status

Implemented 2026-08-22 on `ref/design_revamp`. The persistent band is a
`StateBandView` over existing `Screen` state, not a second state machine.
It uses the honest `Region::StateBand`: volatile like palette chrome, but not
`Region::Live`, so it cannot arm model-content cementing by itself.

The band reserves the composer/status tail before rendering and shrinks to its
available budget; at impossibly short heights it retains one state row and is
clipped rather than cementing in-progress model text. `phased-llm-live` yields
phase wording to the band, while `terminal-blocks` renders its current terminal
block in the band and returns it to durable history after the next prompt.
Approval continues through `Screen::active_modal()` precedence. Raw approval
arguments are deliberately omitted from the band because they can contain
credentials.

The implementation added six new snapshots, a 1,024-case repaint sweep arm,
height and combination tests, plus production-path profiling and benchmark
workloads. No pre-existing snapshot moved. The brief below is retained as the
historical implementation record.

## Historical implementation brief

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
5. §"The design study, Direction B" **below**. The study lives in a private
   artifact that is not reachable from a build environment — do not try to
   fetch it. Everything Phase 6 needs from it is reproduced here.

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

## The design study, Direction B ("Spine")

Reproduced so this handoff is self-contained. This is the target shape, not a
literal rendering to match byte for byte.

```
❯ clean up the stale worktrees

✓ Bash  git worktree list                                        0.1s
  /Users/dev/pluto              41a000d [main]
  /Users/dev/wt/ref-design      e5a3a19 [ref/design_revamp]
✓ Read  .git/worktrees/ref-design/gitdir                         0.0s

━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
◆ HELD  1 call needs approval  · held 6s · turn 41s
  reason: the model asked to bypass the sandbox
  cwd /Users/dev/pluto
  $ git worktree remove --force /Users/dev/wt/ref-design

  ▸ 1 Approve once
    2 Approve for this session
    3 Approve for this project · expires in 8h
    4 Reject          5 Reject with feedback
  1–5 choose · ↑↓ move · ↵ confirm · esc reject
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
[build]  ctx 31k/200k  in 22.7k  out 2.4k  · held
```

The claims being tested, verbatim from the study:

- **Wins.** State has one address — approval, budget, steer and fault all reuse
  the same two rows. Destructive prompts land in a band that history cannot
  imitate. Scrollback stays clean because no spinner frame or transient row
  ever cements.
- **Costs.** 2–8 permanent rows of live tail, expensive on a 24-row terminal.
  It detaches a running tool from its own output, so per-call progress needs a
  second cue. And it needs a rule for what the band says when two things are
  true at once — held *and* a steer queued.

That last one is a real design question, not a footnote. Answer it explicitly.

Cross-cutting policies the study sets, which the band inherits:

- **Colour has four meanings and no fifth.** Green = finished/succeeded; amber
  = in flight, queued, nonterminal warning; red = failed, faulted, sandbox
  bypass; **violet = waiting on *you*, approvals only**. Violet is reserved
  hard enough that its appearance alone means "Pluto is blocked on a human"
  without reading a word. Anything outside the four is dim or default.
- **Motion.** One spinner on screen at a time; individual rows show elapsed
  time instead. Spinner frames never cement. Elapsed clocks tick at 1s, not
  100ms. Under `NO_COLOR` or a non-TTY every glyph needs a text equivalent
  (`[ok]`, `[held]`, `[fail]`). Nothing flashes.
- **Zen.** Zen drops the header, the box rim and the status line — but not the
  state row. A distraction-free mode that hides whether the agent is running is
  not distraction-free, it is uninformative. Zen keeps one row:
  `◇ 2 running · 22s`.
- **Narrow widths.** Degrade by dropping columns, never by truncating identity.
  The state glyph and the elapsed clock are the last things to go.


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

**A. `cement_live` fires on height pressure, and the band supplies it.** At the
end of `layout_impl`:

```rust
let cement_live = !overlay_visible && has_live && live_height > term_height.max(1) as usize;
```

Read what this actually does before designing around it. It is a flag on the
frame; `normalize` turns it into `screen.cement_live_prefix()`, which promotes
the **model's live transcript content** into cement. It does *not* promote
rendered rows by region, so band rows are never themselves turned into
scrollback whatever tag they carry.

The real hazard is the other direction: an always-present, variable-height band
raises `live_height` on every busy frame, so height pressure created by
**chrome** can cement the assistant's in-progress text early. Decide explicitly
what the band does when it plus the composer exceed the terminal — it must
shrink, and it must not be what pushes transcript content into history. Assert
that directly: same transcript content, band on and off, at a height where only
the band-on case overflows, and the cemented set must be identical.

**B. Which `Region` does the band occupy?** `Region` lives in
`pluto-tui/src/render.rs` and controls three things: cement vs not, the
`has_live` flag above, and the total order pinned by `region_rank` and
`golden_region_tags_per_layout_and_width`.

`Region::Live` is **wrong** — `has_live` is keyed to it, so an always-present
band would arm the `cement_live` decision on every busy frame, which is trap A.

That leaves two defensible options, and the difference is legibility, not
mechanism:

- **`Region::Palette`** — already has the semantics the band wants: counts
  toward `live_height`, does not set `has_live`, sits directly above the
  composer, never cemented. No framework change. Cost: the tag lies. Frame
  dumps and region goldens would call band rows "Palette", and both can be on
  screen at once.
- **A new `Region::StateBand`** — the tag is honest and the goldens stay
  readable, at the cost of one framework variant and updating every exhaustive
  match on `Region`. Note `Palette` is already an application-shaped name
  living in the framework, so this sets no new precedent.

Pick one and say why. Either way the boundary check must stay clean:
`rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src`.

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
`AGENTS.md` §8. Specifically: which `Region` the band uses and why (trap B),
what happens when the band cannot fit and how you keep it from cementing
transcript content early (trap A), and how it combines with the two shipped
experiments that already render into the live region (trap C).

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
