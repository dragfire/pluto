# Live task panel for `update_plan`

Status: proposed. Written for external review before implementation.

## What exists today

`feat/update-plan-tool` (commits `1fc427d`, `23f5166`) landed the engine tool:

- `pluto-engine/src/tools/plan.rs` — `update_plan`, full-list replace over
  `pending | in_progress | done`, returning `{items, done, total}`.
- `PlanLedgerHandle` on `ExecutionContext` (`tools/context.rs`), wrapping
  `Arc<Mutex<Vec<PlanItem>>>` with poison recovery, in the shape of
  `ChangeLedgerHandle`.
- `ContextAssembler.plan` (`context.rs`) — the current list is appended as a
  trailing system message after the trim, so it outlives the trim that elides
  the tool result which established it, and stays out of the cached system
  prefix.
- CLI: `KnownTool::UpdatePlan`, `CallClass::Plan`, and a `PlanResult` renderer
  that turns the report into `●`/`◐`/`○` rows.

## The problem this plan solves

In a real run the tool works and the rendering does not. Six `update_plan`
calls in one turn produce six one-line rail rows:

```
╭─ They've given me five steps. · 7 tools
│ ✓ Updated plan
│ ✓ Explored 2 calls · pluto-engine/src/tools, src/tools/mod.rs
│ ✓ Updated plan
│ ✓ Searched fn grant_key
│ ✓ Updated plan
╰─
```

Two causes, both in the CLI:

1. **Promotion.** A call gets its own block beneath the receipt only if
   `is_promoted_call` says so, and that is gated on `toolview::is_mutation`
   (`components/transcript/render.rs:1731`). `update_plan` is not a mutation,
   so it renders as a rail row exactly like `list_directory`. The checklist
   body is reachable only through `/expand`.
2. **Body budget.** A plan takes the opaque budget,
   `MAX_TOOL_BODY_LINES = 3` (`toolview.rs:25`), so even when expanded a
   five-item plan shows three rows and `+2 more`.

Fixing (1) by promoting every plan update is the wrong shape. A plan is not an
event log; it is one mutating value. Six cemented checklists means five
superseded copies, and the reader has to find the last one to know the state.

## The proposal

Render the current task list as **live chrome in `Region::StateBand`**, updated
in place, and **cement a single final snapshot when the list leaves that live
state**. `update_plan` stops producing transcript rows entirely.

```
╭─ They've given me five steps. · 7 tools
│ ✓ Explored 2 calls · pluto-engine/src/tools, src/tools/mod.rs
│ ✓ Searched fn grant_key
│ ✓ Read src/tools/bash.rs
╰─
◆ Thinking · 17.8s

  ● List pluto-engine/src/tools
  ● Read tools/mod.rs and name every registered tool
  ● Read the Tool trait; state the execution_requirement default
  ◐ Search for grant_key and name each overriding tool
  ○ Report which tools can require host approval
```

`Region::StateBand` is the right home and is already documented as such:
"Persistent application state rendered immediately above the composer… volatile
chrome; unlike `Live`, it must not arm an application's model-content overflow
policy" (`pluto-tui/src/render.rs:117`). The band already has a row budget
computed after reserving the composer (`ui/view/layout.rs:160-171`), so a tall
list can never evict the editor.

### Why not the alternatives

| Option | Why not |
| --- | --- |
| Promote every `update_plan` call | Five superseded checklists per turn; the reader must scan for the newest. |
| Promote only the last call per receipt | Needs cross-call knowledge in a per-call predicate (`is_promoted_call`), and still shows nothing while the turn is running — which is when the list is most useful. |
| Leave it in the rail, raise the budget | Keeps the list one `/expand` away at all times. The list is state the user should see without asking. |

## Naming: a collision to settle first

`plan` is already taken in `pluto-cli`, and it means something else:

- `ui/plan.rs` — parsing the plan agent's `## Implementation Plan` out of
  assistant markdown (`PlanExtractError`, `PlanArtifact`).
- `ui/components/plan_handoff.rs` — the handoff modal for that artifact.
- `AgentSpec::plan()` — the built-in plan agent.

The landed commit already added `CallClass::Plan` and `PlanResult` to
`toolview.rs`, which overloads the word inside one crate.

**Decided: `TaskList`.** The engine tool stays `update_plan` — it is what the
model reads, and "plan" is the right word in a prompt — and every CLI surface is
named after *tasks*: `TaskListState`, `TaskListView`, `Screen::task_list`,
`CallClass::TaskList`, `cement_task_list`. The two symbols the landed commit
introduced (`CallClass::Plan`, `PlanResult`) are renamed as part of this work;
`PlanResult` is deleted outright in favour of the engine's `PlanReport`.

**One exception, and it is not optional.** `KnownTool` derives its wire names
from its variant names via `strum(serialize_all = "snake_case")`, and
`every_known_tool_exists_in_the_engine_registry` (`ui/toolview.rs:1613`) pins
each one to a registered engine tool. `KnownTool::UpdatePlan` therefore keeps
its name, because renaming it to `TaskList` would silently change the wire name
to `task_list` and fail that test. The variant name mirroring the wire name is
the invariant that test exists to protect; do not paper over it with a
`#[strum(serialize = "update_plan")]` attribute, which would reintroduce exactly
the drift the pin was written to catch.

So: `KnownTool::UpdatePlan` (wire identity) classifies into `CallClass::TaskList`
(presentation vocabulary). That split is already the documented purpose of the
two types — `toolview.rs:56-66` says the wire names must not drift, while the
vocabulary around them is "presentation vocabulary… that the engine has no
business owning."

## Scope: this run only

**The task list does not survive a process restart, and this plan does not make
it.** `ExecutionContext::with_policy` builds a fresh in-memory ledger
(`pluto-engine/src/runtime.rs:362`, `:485`), and a resumed session gets a fresh
runner (`pluto-cli/src/runtime/bootstrap.rs:123`). Nothing writes the list to
the session store.

An earlier draft proposed `AgentRunner::session_plan()` to repopulate the panel
on `--resume`. That was wrong twice over: it would query a ledger that is empty
by construction, and it contradicted this document's own out-of-scope section.
It is removed, along with the `UiCommand` and effects plumbing it implied.

The consequence is symmetric and worth stating plainly, because it affects the
*model* as much as the panel: after a resume, `ContextAssembler.plan` also
injects nothing, so neither the user nor the model can see a plan written before
the restart. That is a real limitation of the landed tool, not something this UI
work introduces. Making it survive needs a history-backed revision and ledger
reconstruction, which is a separate piece of work — see "Follow-up" below.

## Ownership and data flow

The engine owns the list; the CLI holds a copy to render. Only one source is
needed, because `Screen` outlives a turn in-process:

`AgentEvent::ToolResult` for `update_plan` reaches `Screen::on_tool_result`
(`ui/screen/agent.rs:85`) → deserialize the engine's own `PlanReport` (see
"One wire type" below) → store on `Screen`. No engine query, no async effect, no
reducer command.

Direction of dependency: the engine never learns the panel exists.

## One wire type, defined once

`PlanReport` currently derives only `Serialize` and keeps its fields private, so
the landed CLI-side `PlanResult` in `toolview.rs` is a *second, independent
definition* of the same JSON. That makes the tool's serialized output an
accidental frontend API, with two task and status types that can drift apart
silently.

Fix before any panel work:

- `pluto-engine/src/tools/plan.rs` — `PlanReport` derives `Deserialize` as well
  as `Serialize`, and exposes its contents (accessors, or `pub` fields since it
  is a plain data-transfer object — the repo rule allows `pub` fields exactly
  there). `PlanItem`/`PlanStatus` already round-trip.
- Add an engine test that a `PlanReport` survives a serialize/deserialize round
  trip, so the shape the CLI reads is pinned by the crate that writes it.
- `pluto-cli` deletes `PlanResult`, `PlanEntry`, and their status-string
  matching, and deserializes `pluto_engine::tools::plan::PlanReport` instead.
  The glyph mapping becomes a `match` on `PlanStatus`, exhaustive — so a new
  status variant is a compile error in the CLI rather than an item silently
  rendering as pending.

This also deletes the "unknown status renders as pending" branch and its test:
with one shared closed enum there is no unknown status to degrade.

## State machine

`Screen` gains:

```rust
/// The session's task list as `update_plan` last left it, plus whether the
/// live panel has already been cemented for this list.
task_list: Option<TaskListState>,
```

`TaskListState` holds the engine's report verbatim plus one presentation flag:

```rust
struct TaskListState {
    /// The engine's report as it arrived, counts included. Stored whole rather
    /// than unpacked into items: `PlanReport::of` owns the rule that
    /// `in_progress` is not `done`, and a second count here is a second place
    /// for that rule to be got wrong.
    report: PlanReport,
    /// Whether this revision has already been cemented.
    cemented: bool,
}
```

An earlier draft stored `items` alone while its tests demanded `done`/`total`
come from the engine — values that would then have had nowhere to live. Either
store the report or derive the counts locally; do not describe one and test the
other.

Transitions:

Two concepts, deliberately separate. **A turn ending is not the list leaving
live state.** An earlier draft conflated them: it cemented at turn end and set
`cemented`, with no transition that reopened the panel — so the list the
document claimed was kept "for the next turn's panel" would never render again.
Resetting the flag per turn instead would re-cement an unchanged revision once
per turn, breaking the once-per-revision invariant.

| Event | Effect |
| --- | --- |
| `ToolResult{name: "update_plan", status: Ok}` | Deserialize; replace `items`; `cemented = false`. |
| `ToolResult{name: "update_plan", status: Err}` | No change, and the failure stays visible in the rail. The engine rejected the call, so the previous list still stands — mirroring the engine's own "a refused call leaves the previous plan standing". |
| `PromptTurnComplete` / `PromptTurnCancelled` | **Nothing.** The panel stays live across the turn boundary. |
| `SteerQueued` / `SteerApplied` / `SteerRejected` | **No direct task-list change.** A steer is an instruction to the model, not a statement about the list. Only a subsequent successful `update_plan` replaces the report. |
| Successful `update_plan` after a steer | Replace the report in place; `cemented = false`. The superseded incomplete revision is **not** cemented — it did not leave live state, it was revised. |
| Failed or cancelled `update_plan` after a steer | Preserve the existing report; reveal the failed/cancelled rail row, exactly as outside a steer. |
| Every item becomes `Done` | Cement once; panel goes dark; the report is retained so a later update reopens it. |
| `update_plan` returns an empty list | Cement any uncemented revision, then clear. |
| The interactive session ends | Cement any uncemented revision. |

The invariant: **a revision is cemented at most once, and only when it leaves
live state.** Leaving live state means completed, cleared, or the session
ending — never a turn boundary.

### Steering cements a segment mid-turn

`Screen::apply_steer` (`ui/screen.rs:2437`) calls
`Transcript::settle_and_cement` (`ui/transcript.rs:177`) before cementing the
steer's echo — `flush_batch()` then `cement_live()`. So a steer is a **third
place a receipt is cemented**, alongside the turn-enders and
`close_activity_segment_if_settled`.

It is *not* a mid-call event. The engine applies a queued steer only at a safe
boundary — `steer_boundary` in `agent/runner.rs:1413` requires either an LLM
response that requested no calls, or a `ToolCompleted`/`ToolFailed` transition
out of `ExecutingTools`. A steer therefore arrives **after** the current tool
boundary, never while an `update_plan` call is in flight, and the visibility
transitions above are unaffected by it.

What still matters is that `settle_and_cement` is reached from a path the calls
did not trigger:

- The "no receipt without visible content" invariant applies here too. A steer
  arriving after a turn whose only calls were hidden must cement the steer's
  echo and **no** empty activity frame above it. This is the likeliest place for
  a stray `╭─ ╰─` to appear, precisely because the cement is triggered by
  something other than the calls themselves.
- `flush_batch` runs first, so a batch containing a hidden call settles here as
  well as at turn end. The batch-flush test therefore needs a steer variant, not
  just a turn-end one.

The panel itself is untouched by all three steer events: it is band chrome, not
transcript content, and `settle_and_cement` does not reach it.

### Session-end cementing: kept, with a named hook

Without it, an incomplete list leaves *no* trace anywhere. The panel is volatile
band chrome and the successful calls that built it are hidden, so a plan
abandoned at exit would vanish entirely — which is worse than the six-copy
problem this design set out to fix.

The hook is real and already has one shape. Three sites end an interactive run:
the confirmed `Ctrl+C` (`ui/state.rs:296`), `UiCommand::Quit` (`ui/state.rs:455`),
and `ExecutionOutcome::LaunchSession` (`runtime/effects.rs:444`), which rebuilds
the run for a resumed session and discards the `Screen`. All three route through
one `Screen::cement_task_list_on_exit()` so there is a single place the next
exit path has to touch.

That is also the weakness, and it is worth naming: nothing makes a *future*
fourth exit path call it. The mitigation is a test that asserts each known site
does, which catches removal but not addition. If review would rather cut the
scope than accept that, dropping this row and its hook is a clean subtraction —
the cost is stated in the first paragraph above.

Tests for it specifically:

- Reducer: each of the two `Quit` sites cements an uncemented list exactly once,
  and cements nothing when the list is already cemented or empty.
- tmux (`tests/tmux_resize_reflow.rs` or a new `tmux_task_panel.rs`): open a
  plan, exit, and assert the checklist rows are present in the pane's scrollback
  *after* the process is gone. This is the only assertion that proves the final
  frame actually reached the terminal rather than being painted into volatile
  chrome that the exit cleared — which is exactly the failure this hook exists
  to prevent, and it is not observable below the terminal boundary.

An incomplete list therefore stays on screen between prompts, which is the point:
the user can see what remains outstanding while typing the next message.

## Rendering

### Live panel

New `ui/components/task_list.rs` (`TaskListView`) plus `ui/task_list.rs` for
the state, following the split documented in `ui/components/mod.rs:17-31`.

- Rows are `● ` / `◐ ` / `○ ` plus the item content, truncated to width.
- Glyph choice and its rationale carry over from the landed work: one circle
  family reads as a fill level; `◐` is the resting frame of the circle cycle.
- **Static, not animated.** The band is repainted on tick and *could* animate,
  but `in_progress` is a claim the model wrote into a tool argument, not an
  observation of work. A spinner there would keep spinning after the turn ends
  and on an item the model forgot to close. This follows the reasoning already
  recorded at `components/transcript/render.rs:56-63` and
  `regression_seeds.rs:2552`.
- Ink: done muted, in-progress in the active/status role, pending muted. Colors
  come from `Theme` roles — no literals.

### Height policy

The band's budget is already computed after the composer is reserved, so the
panel yields rather than evicting the editor. Within that budget:

- Cap the panel at `MAX_TASK_ROWS` (propose 8) plus one summary row.
- When the list exceeds the cap, keep the `◐` item visible: render the window
  around it and a muted `+N more` tail. Truncating from the end and losing the
  current item is the failure mode to test for.
- At a budget below three rows, render a single collapsed row
  (`◐ Search for grant_key · 3 of 5 done`) rather than a partial list.
- **Decided: existing turn-state chrome outranks the panel.** The panel and the
  existing band content (`cancelling`, model-quiet, and the rest of
  `StateBandView::rows`) compete for one budget. The panel renders *below* those
  rows and is the first thing to yield when the budget tightens — down to
  nothing, if the turn-state rows need the space.

  The turn-state rows answer "can I interrupt this, and is it still alive?",
  which is time-critical and unavailable anywhere else. A task list is
  reference material: it does not change while the user reads it, and the same
  information reaches the transcript when the list is cemented. Losing a row of
  it for a few frames costs nothing; losing the cancellation affordance while a
  turn is running is the failure the band exists to prevent.

  Concretely: `StateBandView::render_limited` keeps its current rows first, then
  calls `TaskListView::render_limited` with whatever budget remains. A test must
  pin that a full task list never displaces the `cancelling` row, since that is
  the exact inversion this decision rules out.

### Cemented snapshot

Reuse the `cement_session_diff` pattern (`ui/screen.rs:1220`): build a
`LiveContent::ToolComplete` under a synthetic name so `toolview` renders it,
rather than inventing a `LiveContent` variant. The landed `PlanResult` renderer
already produces exactly the block wanted:

```
  ⏺ Updated plan                                      5 of 5 done
      ● List pluto-engine/src/tools
      …
```

Three changes to the landed rendering:

1. Give a task-list body its own budget, `MAX_TASK_BODY_LINES` (propose 16),
   rather than `budget: None`.

   `None` was the earlier proposal, by analogy with a mutation whose diff *is*
   the result. The analogy does not survive the numbers: the engine bounds a
   list at 64 items, and 64 items at width 20 wrap to well over a hundred rows
   dumped into scrollback at once. A truncated diff is useless, which is why
   mutations render whole; a truncated task list is still perfectly readable and
   `/expand` recovers the rest.

   16 is chosen so the realistic case — three to ten items — renders whole and
   the pathological case stays bounded. `is_truncated` counts items against the
   same constant, and `agrees_with_tool_view` pins the two together. The landed
   commit's boundary test moves from `MAX_TOOL_BODY_LINES` to this constant.

   The live panel's own cap (`MAX_TASK_ROWS`, below) is a separate number for a
   separate reason: the panel competes with the composer for the viewport, the
   cemented block does not.
2. A **successful** `update_plan` contributes no rail row — the panel is its
   rendering. A **failed** one keeps its row: the panel did not change, and the
   failure is the only signal the user gets.

   This must not be done by short-circuiting `Screen::on_tool_result`.
   `Transcript::on_tool_result` (`ui/transcript.rs:746`) is also what removes
   the call from `running`, resolves its live activity row, settles batch
   membership, and calls `close_activity_segment_if_settled`. Skipping it
   strands the call in `running` forever, leaves a batch unflushed, and hangs
   the busy state.

   Settlement is therefore unconditional, and hiding happens at row
   construction. `ActivityCall` (`ui/screen.rs:169`) gains:

   ```rust
   /// Whether this call renders a row of its own. `update_plan` does not while
   /// it is in flight or once it has succeeded: the live task panel is its
   /// rendering, and a row would restate a list the reader can already see. A
   /// *failed* or cancelled one does — the panel did not update, so the row is
   /// the only report of it.
   pub(crate) fn is_rail_visible(&self) -> bool {
       match (KnownTool::parse(&self.name), self.status) {
           (Some(KnownTool::UpdatePlan), None | Some(ToolStatus::Ok)) => false,
           _ => true,
       }
   }
   ```

   **Pending calls are hidden from dispatch**, not shown and then withdrawn.
   The row must never flicker into existence for the fraction of a second an
   `update_plan` takes.

   The transition to visible on failure is safe, and the reason is structural
   rather than incidental: `close_activity_segment_if_settled`
   (`ui/transcript.rs:334-337`) returns early while `running` is non-empty, so a
   segment cannot cement while the call is pending. Visibility changes only at
   the instant `status` moves `None → Err`, and until that instant the call was
   in `running`. A hidden call therefore cannot be revealed into an
   already-cemented receipt. The call also stays in `activity.calls` throughout
   — only rendering filters — so it reappears in its original dispatch position
   with no reordering.

   The required sequence, to be tested exactly as written:

   ```
   ToolStarted(update_plan)  → hidden
   ToolResult(Ok)            → remains hidden
   ToolResult(Err)           → visible, in original dispatch position
   ToolResult(Cancelled)     → visible, in original dispatch position
   ```

   Cancellation arrives as `AgentEvent::ToolResult { status:
   ToolStatus::Cancelled, .. }` (`agent/protocol.rs:248`). There is no
   `ToolCancelled` agent event; an earlier draft named one that does not exist.

   `fold_activity_calls` (`components/transcript/render.rs:1236`) and the
   receipt/rail renderers filter on it. Because visibility is derived from
   `(name, status)` rather than stored, a restored session classifies old calls
   the same way this one does.

   `can_join_activity_calls` must not fold across a hidden call in a way that
   joins two runs that were not adjacent: the fold walks a contiguous window,
   and filtering underneath it would silently merge them.

3. **A receipt with no visible content is not cemented at all.** An empty
   `╭─ ╰─` frame is not an acceptable rendering, and neither is inventing an
   `Updated task list` summary row — that would make the update contribute a
   transcript row, which is the thing this design removes.

   The invariant: *a receipt is cemented only if it has at least one visible
   row or a reasoning heading.* Receipt heading counts (`tool_count_label`,
   `components/transcript/render.rs:1722`) count visible calls only, so a turn
   with three hidden calls and two visible ones reads `2 tools`.

   The turn is not lost by this: the prompt echo and the assistant's response
   still bracket it, and the panel above the composer shows what the hidden
   calls did. A turn consisting of nothing but a successful `update_plan` and no
   assistant text is possible in principle and renders as the panel changing —
   which is the correct rendering of what happened.

## File-by-file

**pluto-engine**

1. `tools/plan.rs` — `PlanReport` gains `Deserialize` and public access to its
   contents; add the round-trip test. Confirm `PlanItem`/`PlanStatus`/
   `PlanReport` are reachable from `pluto-cli` through `tools/mod.rs`.

**pluto-cli**

2. `ui/task_list.rs` (new) — `TaskListState`, storing the engine's `PlanReport`
   whole (counts included), plus the window-around-`◐` selection and the cement
   predicate. No task, status, or count type of its own. All pure; the unit
   tests live here.
3. `ui/components/task_list.rs` (new) — `TaskListView::render_limited(ctx, max_rows)`,
   mirroring `StateBandView::render_limited` (`components/state_band.rs:32`).
4. `ui/components/state_band.rs` — compose the task rows into the band beneath
   the existing rows, sharing the budget.
5. `ui/view/layout.rs` — no new budget arithmetic if the panel renders through
   the band; confirm `band_rendered` still means "any band content".
6. `ui/screen.rs` — the `task_list` field; deserialize in `on_tool_result`;
   `ActivityCall::is_rail_visible`; `cement_task_list`; the three exits.
7. `ui/components/transcript/render.rs` — filter hidden calls in
   `fold_activity_calls`, the rail, and the receipt heading count.
8. `ui/toolview.rs` — delete `PlanResult`/`PlanEntry` in favour of the engine
   type; add `MAX_TASK_BODY_LINES` and use it as the task body's budget, with
   `is_truncated` counting items against the same constant; rename
   `CallClass::Plan` → `CallClass::TaskList` per the naming decision.
   `KnownTool::UpdatePlan` keeps its wire-derived name.

No `UiCommand`, no effect, no reducer arm: there is no engine query.

## Tests

Unit (`ui/task_list.rs`):

- A report deserializes into rows in order, with `done`/`total` taken from the
  engine rather than recounted.
- A failed `update_plan` leaves the previous list standing *and* keeps its rail
  row.
- The window keeps the `◐` item visible when the list exceeds the cap — drive
  it at cap−1, cap, cap+1, and with the in-progress item first, middle, last.
- Cementing: completion cements once; a second completion with no intervening
  update cements nothing; a turn boundary cements nothing and leaves the panel
  live; clearing cements the previous revision exactly once.

Transcript bookkeeping (`ui/screen.rs` / `ui/transcript.rs`) — these are the
tests that would have caught the suppression bug the review found:

- After a successful `update_plan`, `running` is empty and the activity segment
  is settled, even though no row is visible.
- A batch containing a hidden call still flushes.
- The visibility sequence, driven through `on_event` rather than by
  constructing an `ActivityCall`: started → hidden, `Ok` → still hidden, `Err` →
  visible in its original dispatch position among visible neighbours, cancelled
  → likewise. Per the repo rule about testing the boundary a bug crosses, this
  goes through the real event path; asserting `is_rail_visible` directly would
  prove only that the predicate matches itself.
- A turn whose calls are all hidden cements **no** receipt — not an empty frame,
  not a summary row.
- A receipt heading with three hidden and two visible calls reads `2 tools`
  (`tool_count_label`, `components/transcript/render.rs:1721`).
- A hidden call between two runs of explore calls does not cause them to fold
  into one row.

Steering, all driven through the event path:

- `update_plan` → panel A; `SteerQueued`, then `SteerApplied` → the panel is
  still A, unchanged. Same for `SteerRejected`.
- A successful `update_plan` after a steer replaces the report in place and
  cements nothing — the superseded revision was revised, not retired.
- A failed `update_plan` after a steer leaves the report standing and reveals
  its row.
- A steer arriving after a turn of hidden-only calls cements the steer echo and
  no empty activity frame (`apply_steer` → `settle_and_cement`,
  `ui/screen.rs:2442`).
- A batch holding a hidden call flushes on the steer path, not only at turn end.

Golden (`ui/view/tests.rs`, widths 20/40/80):

- Panel with a mid-list `◐`.
- Panel truncated by the cap.
- Panel yielding entirely to a tight band budget.
- A full task list with `cancelling` active: the `cancelling` row survives and
  the panel is what gives way, never the inverse.
- The cemented snapshot after completion.
- **A 64-item list at width 20**, both live and cemented. This is the engine's
  ceiling and the width where wrapping is worst; it pins that neither surface
  can flood the viewport, and it is the test the `budget: None` proposal would
  have failed.

Regression seeds (`ui/regression_seeds.rs`) — per the crate rule that a bug
found through a golden or the sweep gets a named seed:

- The panel never pushes the composer off screen at height 6.
- The panel is absent from `Region::Cement` on every frame until cemented.

Sweep: `PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants`. The
panel is a new live surface, so "only cement reaches scrollback" and "live lines
stay on screen in order" both now cover it. Per `pluto-cli/AGENTS.md`, verify
the properties can fail against a deliberately reintroduced defect — push a
panel row into `Region::Cement` and confirm the sweep reports it.

Mock end-to-end (`tests/mock_headless.rs`): a scripted turn that calls
`update_plan` three times and asserts the event log carries three results and
the final list — the panel itself is not observable headlessly, but the
suppression of rail rows is a behavior change worth pinning below the terminal.

tmux (`tests/tmux_resize_reflow.rs`): the panel is real-terminal-visible chrome
whose height interacts with reflow. Add one case — a plan open across a resize —
only if the golden and sweep coverage above leaves the composer-visibility
question unanswered. Per the crate rule, do not duplicate what is already proven
below the terminal boundary.

Per-change gates: `cargo test -p pluto-cli`, `cargo test --workspace`,
`cargo fmt --check`, `cargo clippy -p pluto-cli --all-targets -- -D warnings`,
`cargo check -p pluto-cli --all-targets`.

Profiling (`pluto-cli/AGENTS.md` requires an explicit answer): this adds a
render state and a per-frame row computation on the band's hot path, so
`ui/profile.rs`'s state-band workload gains a variant with an open task list,
and `ui/bench.rs` gains the matching case beside `StateBandQuietModel`.

## Open questions for review

None. Every question raised in review is resolved below; the plan is
implementation-ready.

Resolved in review, recorded so the reasoning is not relitigated:

- Turn end does not cement; only completion, clearing, or session end does.
- There is no engine query and no resume path (see "Scope").
- Settlement is unconditional; hiding is a render-time classification.
- Pending `update_plan` calls are hidden from dispatch, never shown and then
  withdrawn; failure and cancellation reveal the row in place, which is safe
  because a segment cannot cement while the call is in `running`.
- A receipt with no visible rows and no heading is not cemented at all.
- One wire type, defined in the engine, stored whole so the counts have a home.
- Session-end cementing is kept, routed through one `Screen` method, with a
  tmux assertion that the final frame reaches scrollback.
- CLI surfaces are named `TaskList`; the tool stays `update_plan`; the
  `KnownTool` variant keeps its wire-derived name.
- Steer events never touch the list. A steer is a third mid-turn cement point,
  arriving at a tool boundary rather than mid-call (`runner.rs:1413`), and the
  empty-receipt and batch-flush invariants must hold on it.
- The cemented block is truncated at `MAX_TASK_BODY_LINES`, not unbounded; the
  64-item-at-width-20 golden is what holds that.
- Existing turn-state band chrome outranks the panel; the panel yields first.

## Follow-up: making a plan survive a restart

Not part of this work, but the shape is worth recording since the review raised
it. The tool would write each revision into session history as a durable entry,
and `ExecutionContext` would reconstruct its ledger from the last such entry at
runner construction. That restores the list for the *model* (through
`ContextAssembler.plan`) as well as the panel, which is the more valuable half.
It needs a history entry kind and a store migration, and it should be decided on
its own merits rather than smuggled in behind a rendering change.

## Out of scope

- Persisting the list across process restart (see Follow-up).
- `pluto-acp` rendering.
- Any animation of the in-progress marker.
- Editing the list from the UI. It is the model's state; a user-editable list is
  a different feature with its own concurrency question.
