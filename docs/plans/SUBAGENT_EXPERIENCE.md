# Subagent experience plan

> **Status: PHASES 0–4 SHIPPED EXCEPT THE PHASE 3 SWEEP EARLY-OUT; REMAINING WORK PROPOSED.**
> This plan covers delivery correctness,
> tool-call presentation, a persistent background count, a switchable child
> session view, and human steering of a live child. Operation-scoped collection
> ([SUBAGENT_RESULT_COLLECTION.md](SUBAGENT_RESULT_COLLECTION.md)) has shipped
> and is assumed present. The shipped design is
> [done/SUBAGENTS.md](done/SUBAGENTS.md).
>
> Phase 0 landed in `245d8fd`. Phase 1 split in two on contact with the code —
> classification, then the `SubagentId` → child metadata join — and both have
> landed. The completion work adds confirmed awaited usage and elapsed time,
> restores full report expansion, and covers child identity across two processes.
> Phase 2 adds supervisor-owned capacity accounting and a persistent statusline
> count that remains visible while slots are occupied.
> Every section is kept for the rationale and the review lessons; see
> [Phase 1](#phase-1--subagent-tool-calls-render-as-raw-json). Phase 3 pushes
> spawn completion notices to the root and defers the root's final answer;
> its sweep early-out remains proposed. Phase 4 ships the switchable child
> session view. Phase 5 is an open decision. Phase 6 is deferred.

## Boundary

Seven phases, ordered so each lands independently. Phase 0 fixed a shipped
defect and has landed. Phase 1 is presentation plus a narrow engine completion
contract: the awaited result carries confirmed terminal usage and elapsed time,
without waiting for UI event delivery. Phase 2 is presentation plus one narrow
engine snapshot of admission occupancy and capacity (see that phase).
Phase 3 is engine delivery. Phases 1, 2, and 4 affect renderer invariants and need
the heavy proptest sweep. Phase 5 is a decision, not code.
Phase 6 is deferred: humans steer children through the root.

The `delegate` mode surface (`await` / `spawn` / `detached`) does not change
here. Removing `await` is deferred to Phase 5 and is explicitly out of scope
until Phase 3 is measured.

## Phase 0 — `subagent_status` rejects its own cursors — **SHIPPED (`245d8fd`)**

A shipped defect, now fixed. Any status response carrying a continuation failed
the whole tool call.

- The supervisor emitted `format!("sa2:{}:{after}:{high_water}", …)`
  (`supervisor.rs:4372`), which contains `:`.
- `is_wire_cursor` accepts only `[A-Za-z0-9_-]`
  (`tools/subagent.rs:1533-1539`).
- `project_status` validates the **outbound** cursor before returning it
  (`tools/subagent.rs:1583`), so the call returned `InvalidStatusCursor` instead
  of a page.

The model got nothing — not a degraded page. Any root with more children than
the page limit was affected, and a model passing a small `limit` hit it on the
first call.

Fixed by separating the `sa2` cursor with `_`. Not `-`: signed ordinals carry
their own minus sign, which is why `sa1` could not keep it. No `sa2:` parse
branch was retained, because the inbound validator rejects `:` before
`parse_cursor` runs and `project_status` is the only projection, so no such
cursor ever reached a caller and the branch would be unreachable.

```
  MODEL                TOOL LAYER                      SUPERVISOR
  ─────                ──────────                      ──────────
  subagent_status ───► validate inbound cursor ───────► build page
  {limit: 1}           (tools/subagent.rs:1184)             │
                                                            │ next_cursor =
                                                            │ "sa2:<fp>:0:4"
                                                            │  ▲ contains ':'
                       project_status ◄─────────────────────┘
                       (tools/subagent.rs:1583)
                             │
                             ├─ validate_cursor(OUTBOUND next_cursor)
                             │        │
                             │        └─ is_wire_cursor rejects ':'
                             │           (tools/subagent.rs:1533-1539)
                             ▼
  ◄── InvalidStatusCursor ───┘   whole call fails; the page is discarded

  The producer and the validator are both correct in isolation.
  No test crosses the seam between them.
```

The separator now matches the result cursors that already pass this validator
(`sr1_<scope>_<after>_<high-water>`). Widening `is_wire_cursor` was rejected: it
is the one place keeping cursor text to a safe byte set.

### Why two green tests sit either side of this

- `status_page_projects_ordinal_failures_without_raw_record_details`
  (`tools/subagent.rs:2816`) drives the real registry but hard-codes
  `next_cursor: None` (`:2843`), so the outbound validator never sees a cursor.
- `page_status_preserves_bad_ordinal_slots_and_advances_signed_cursor`
  (`supervisor.rs:6832`) produces a real `sa2:` cursor but never passes it
  through `project_status`.

This is the `AGENTS.md` rule about not supplying the value whose use is in
question, in mirror image: the test supplied `None` for the exact value whose
validation was in doubt. Producer green, validator green, seam broken.

The regression test drives `subagent_status` through the **real registry** with
more children than the limit and feeds the returned `next_cursor` back into the
same tool — asserting the cursor's shape would not have been sufficient. It is
`a_paged_status_cursor_survives_the_tool_layer_and_is_accepted_back`
(`supervisor.rs`), and it lives on the supervisor side because that is where a
real supervisor and real children already exist; it builds the tool registry
exactly as `runtime.rs:711` does.

It was verified to fail twice: with the `:` separator restored, where the
**first** call dies with `InvalidStatusCursor` and no page is returned; and with
the cursor's `{after}`/`{high_water}` fields transposed, where the **feed-back**
call fails instead. The second mutation was drawn from the cursor format rather
than from the known defect, and a shape assertion would have survived it.

## Phase 1 — Subagent tool calls render as raw JSON

> **Classification, identity join, full report expansion, late identity refresh,
> real process-restart coverage, and awaited completion metrics SHIPPED.**
>
> Phase 1 split in two because its halves have different costs, and the split
> is clean: classification is leaf-level and self-contained, while the join
> changes what a cemented entry carries and has to survive a restart.
>
> | Half | State | What it covers |
> | --- | --- | --- |
> | Classification | shipped | all five tools classed and named from their own payloads; `prompt` and `text` excluded; awaited summaries inline; a report body per child for the tools that act on several |
> | Identity join | shipped | `subagent_send`, `subagent_cancel` and every list a collected report or a status page reports by id now read `#<ordinal> <agent>`, live and after a resume |
> | Awaited completion | shipped | reported input/output totals and persisted elapsed time travel with the confirmed terminal outcome, independent of UI event ordering |
>
> The fallback is still a shortened id, not `#?` — a child whose records this
> process never loaded has to stay identifiable — and it stays live and tested
> on the same rows the join reaches.
>
> One claim below needed correcting against the code: `subagent_status`'s
> result **does** carry `ordinal`, `agent` and `title` per child
> (`snapshot_value`, `tools/subagent.rs`), so its snapshot lines never needed the
> join. Send, cancel, and id-keyed report lines do. Awaited spend now comes from
> its durable tool-result payload instead of the UI child map.
>
> Two decisions taken while implementing, both recorded here because the
> section asked for them and neither is reversible for free:
>
> - **Open question 2 — answered: inline, bounded.** An awaited delegate row
>   renders the child's summary as its body under the ordinary
>   `MAX_TOOL_BODY_LINES` budget, with the rest behind `ctrl+o`. The outcome of
>   a delegation is the most useful thing on the row and it pays the same three
>   lines every other tool body pays.
> - **A recognized envelope never renders as the body.** `Some(vec![])` and
>   `None` are different answers in the row builder: a `spawn` result *was*
>   understood and has nothing to show, so rendering its
>   `{"id":…,"ordinal":2,"outcome":null}` would have put JSON back in the
>   transcript — which the first golden caught. An unrecognized output falls
>   back to the raw lines, because that is where a failed call's error text is.
>
> **A collapsed row is not the same thing as no content, and the first version
> of this conflated them.** Having stopped the envelope rendering as the body,
> `subagent_result`, `subagent_cancel` and `subagent_status` were left with an
> *empty* body — and an empty body is not expandable (`is_expandable_tool` is
> `is_truncated`), so `ctrl+o` reached nothing and every failure reason was
> discarded rather than collapsed. A comment in that code claimed "`ctrl+o`
> still reaches the whole payload", which the same commit made false.
>
> The fix separates the collapsed presentation from the expansion content:
> these three rows now build one report line per child, which the ordinary body
> budget collapses to three with a `+n lines` hint. What that restored:
>
> | Row | Was | Now |
> | --- | --- | --- |
> | `subagent_result` | counts only; `failed_rows` omitted from the total, so an all-unreadable page read `Collected 0 of 0 outcomes` | `0 of 2 outcomes — 2 unreadable`, over each slot's reason |
> | `subagent_cancel` | `1 of 2 failed`, reason nowhere | each id's outcome, including `already finished` vs `cancelled`, and each failure's text |
> | `subagent_status` | state tally only | `#1 reviewer · "title" working` per child, plus each unreadable row's reason |
>
> `subagent_status` was not reported but had the same defect, and fixing only
> the two reported rows would have left the third to a later round — the
> "another site compares `mode`" pattern this plan already records once.
>
> Two further notes from the fix:
>
> - **Only the collapsed report cuts lines over 110 display columns.** The budget counts
>   *source* lines, and a child's summary is bounded at 2 KiB — one source line
>   and roughly twenty rendered rows, so three report lines could still fill the
>   screen. Full text, including later summary lines, remains available through
>   `ctrl+o`. The truncation predicate uses the fixed limit so expansion numbering
>   survives resize. The awaited `delegate` row keeps its ordinary body budget.
> - **`#[serde(default)]` does not cover an explicit `null`.** A `"title": null`
>   failed the whole status envelope and discarded the row — counts, tally and
>   every reason with it. Fields that a payload may send as null are `Option`,
>   and entry lists are read tolerantly per entry so a shape modelled wrongly
>   costs one line rather than the report.

`KnownTool` is the closed set of tools the CLI has presentation vocabulary for.
It held eight variants — `ReadFile`, `SearchFiles`, `ListDirectory`,
`EditFile`, `WriteFile`, `Bash`, `UpdatePlan`, `Diff`
(`toolview.rs:72-85`) — and **none of the five subagent tools**.

Consequences, all mechanical:

- `call_verb` returns `None` for an unclassified name
  (`toolview.rs:421-429`), so the row has no verb and reads `delegate(…)` where
  every neighbour names an action.
- `call_target` falls through to `whole(args)` (`toolview.rs:1545-1552`), so the
  **entire raw JSON argument string** becomes the row's target. For `delegate`
  that is the full prompt — frequently kilobytes.
- The cemented form elides at `MAX_TARGET_COLUMNS = 120` (`toolview.rs:47`), but
  the expanded form is unelided by design, so `ctrl+o` on a delegate call shows
  the whole brief.
- Results render as opaque muted output over `MAX_TOOL_BODY_LINES = 3`
  (`toolview.rs:26`). A `subagent_result` payload can carry 32 outcomes at up to
  16 KiB each, so what the user sees is three lines of truncated JSON.

### What the user sees now, and what they should see

```
  ── NOW ──────────────────────────────────────────────────────────────────────
  delegate({"agent":"reviewer","prompt":"Review the finalization retry cap in
  supervisor.rs and confirm the two-phase enum releases its slot on Marked |
  AlreadyTerminal | Missing. Report any…","mode":"spawn","title":"supervisor…
    {"id":"sa_01HQ8XK...","ordinal":2,"outcome":null}

  ── PROPOSED ─────────────────────────────────────────────────────────────────
  ⣾ Delegating #2 reviewer · "supervisor review"…

    Delegated #2 reviewer · "supervisor review"

  ── PROPOSED, await mode (outcome is inline) ──────────────────────────────────
    Delegated #2 reviewer · "supervisor review" · completed · 3 files · 18.4k · 2m14s
      Summary: finalization retry cap is correct; two tests do not restore the…
```

The identity argument is the whole fix. `prompt` is unbounded and is the single
largest contributor to the current verbosity; `title`/`agent` plus the ordinal
is what the user can act on.

### Work

Add five variants to `KnownTool` and give them classes. Follow the `TaskList`
precedent (`toolview.rs:135-141`): it is its own class rather than `Explore`
because grouping would hide the one thing worth seeing. The same argument
applies — "Delegated 3 subagents" hides which three, and the child ordinal is
the handle the user needs to act.

```
  tool name ──► KnownTool::parse ──► CallClass ──► call_verb + call_target
                      │                                      │
                      ├─ Some(variant) ──► classed row: "Delegated #2 reviewer"
                      │
                      └─ None ──────────► OPAQUE: whole(args) becomes the
                                          target (toolview.rs:1552)
                                            ▲
                                            └── all five subagent tools land
                                                here today
```

Required per tool:

| Tool | Identity argument | Headline shape |
| --- | --- | --- |
| `delegate` | `title`, else `agent` — **never `prompt`** | `Delegated #<ordinal> <agent> · "<title>"` |
| `subagent_result` | mode + count | `Collected <n> of <m> outcomes · <k> pending` |
| `subagent_status` | count | `Checked <n> subagents · <state tally>` |
| `subagent_send` | target id | `Sent to #<ordinal> <agent>` |
| `subagent_cancel` | target ids | `Cancelled #<ordinal> <agent>` |

Constraints:

- The ordinal, not the `SubagentId`, is the user-facing handle. It already
  identifies children in the state band (`state_band.rs:274`) and in the
  inspection panel, and it is short enough to scan.
- `prompt` must never reach the target string. It is unbounded and it is the
  single largest contributor to current verbosity.
- An `await` result carries the outcome inline, so its cemented row should carry
  terminal status, changed-file counts, token spend and elapsed time, with the
  summary as the body. A `spawn` result carries no outcome and must not imply
  one.
- `every_known_tool_exists_in_the_engine_registry` pins these names against the
  registry. Extend it; do not weaken it.

### The headline fields are not in the tool payloads

`KnownTool` fixes *classification*; it cannot supply data the payload does not
carry, and the table above asks for data the payload does not carry. The
renderer's whole input *was* `tool_view(name: &str, args: &str, output: &str)` —
no child-state context of any kind. It now takes a fourth argument, a
`ChildIndex`; what follows is the problem that forced it:

| Row | Needs | In the payload? |
| --- | --- | --- |
| `delegate` | `agent`, `title` | **yes** — both are `delegate` arguments |
| `subagent_send` | ordinal, agent | **no** — `SendArgs { id, text }` (`:1221`) |
| `subagent_cancel` | ordinal, agent | **no** — `CancelArgs { ids }` (`:1437`) |
| awaited result | token spend, elapsed | **yes, after the completion change** — optional confirmed fields in the tool output |

So `delegate` renders identity from its arguments and completion facts from its
result. Send, cancel, and id-keyed report lines need a **join from `SubagentId`
to child metadata**, and that join is
UI-owned: `screen/subagents.rs:466` already holds
`children: BTreeMap<SubagentId, ChildView>`, and `ChildView` is where the state
band reads ordinal, agent, title, token spend and elapsed
(`state_band.rs:274-279`).

```
   tool_view(name, args, output)          ChildView (UI-owned)
          │                                 ordinal, agent
          │  args carry only SubagentId
          ▼                                        ▲
   "Sent to #? ?"  ──── needs join ────────────────┘
                        by SubagentId
```

Define the join explicitly, because it changes the renderer's signature and
its failure cases must not be left to discover:

1. **Replay rebuilds rows from durable messages, so in-memory strings do not
   survive.** Replay reconstructs each tool row as
   `LiveContent::ToolComplete { name, args, output, status }` from the persisted
   `Role::Tool` message plus a `tool_call_id → (name, args)` map
   (`transcript/replay.rs:103-118`). Nothing else carries over. An earlier draft
   of this section recommended resolving the join once at cement time and
   storing the finished strings on the cemented entry, claiming that made replay
   identical "by construction" — **it does not.** That guarantees stability only
   within the process that rendered it; after a restart the strings are gone and
   the row is rebuilt from `args` and `output` alone.
2. **Child metadata *is* restored durably — but after the transcript.** A
   further claim in that draft, that a restarted session has no `ChildView`, is
   also wrong. `state.restore_subagents(resumed_subagents)` runs at
   `runtime/event_loop.rs:232`, from durable child records. The problem is
   **ordering**: `restore_identified_transcript` / `restore_transcript` run
   immediately before it (`:227-231`), so a join resolved during transcript
   restore reads an empty child map.

```
   event_loop bootstrap            what a join would see
   ────────────────────            ─────────────────────
   restore_transcript   (:227)  ─► children = {}      ✗ metadata missing
   restore_subagents    (:232)  ─► children = {…}     ✓ but rows already built
```

3. **Unavailable metadata.** A child retired and dropped from the map, or a row
   whose child predates the records, must still produce a sensible row. Specify
   the fallback — a truncated id is acceptable; a blank or `#?` is not — and pin
   it with a test that renders the row with the map deliberately empty.

The recommendation, corrected:

- Define **one typed identity snapshot** (ordinal and agent) and use it for
  **both** live cementing and restoration, so the paths cannot format differently.
- **Reconstruct it from durable child records, not from persisted UI strings.**
  Formatted strings in the transcript would be a second, redundant
  representation of data the child records already hold, and it could drift from
  them.
- **Resolve restored metadata before cementing the restored rows** — reorder so
  child records are available, or resolve those rows in a second pass after
  `restore_subagents`.
- Test it **across a restart**, per `pluto-cli/AGENTS.md`: a second process
  against the same isolated home, asserting the restored rows carry the same
  ordinals and agents the live session showed. A same-process assertion does not
  cover the boundary this defect lives on.

### The identity half, as shipped

The recommendation above was followed for identity; completion metrics use the
confirmed tool result rather than a live UI reading.

`ChildFacts { ordinal, agent }` is the typed snapshot, and `ChildIndex` maps the
raw id text each payload wrote to it. `Screen::note_call_children` resolves it
from `ChildView` before `on_tool_started` or `on_tool_result` reaches the
transcript; `Transcript` accumulates it; and `cement` freezes the subset the
block's own rows name onto `CementedItem.children`. The subset comes from
`subagent::named_children`, so the parser that reads an id for display is the
one that reports which ids were read — a tool cannot be joined on one surface
and missed on the other.

Validated child events also refresh the accumulator. A send result can remain
held while its tool-batch sibling runs; if `Spawned` arrives before the batch
flush, its identity must be available when the send finally cements. An event
arriving after cement leaves that block and its expansion snapshot unchanged.

Frozen rather than looked up per frame, which the section did not state and
which is the load-bearing reason the facts live on the item at all: a cemented
row is already in the terminal's own scrollback, and a fact arriving one frame
later would change that row's *width* after the fact. A child resolved too late
keeps the fallback permanently — wrong, but stable, and the alternative is a row
that rewrites itself.

Restoration takes the second pass the section offered, not the reorder. The
reorder is not available: `attach_child_to_occurrence` requires the dispatched
`delegate` call that `note_identified_entries` registers during transcript
restore, so records cannot be loaded first. `restore_subagents` therefore ends
by re-freezing every cemented block, which is sound only because bootstrap has
emitted no frame yet.

`subagent_result` and `subagent_status` also use the join for their id-keyed
report lines, beyond the original send/cancel scope. Those lines use ids in the same way
— they are newer than this section, from the collection work — and joining two
of the five while the rest read ids would be the one-name-compared-at-three-sites
shape `AGENTS.md` warns about.

The same-process test drives the two bootstrap entry points in order and guards
their ordering. The real-terminal test
`resumed_subagent_tool_rows_rejoin_child_identity_in_native_scrollback` starts
two Pluto processes against the same isolated home and workspace. It checks
joined send/cancel/result rows in native terminal history, the unchanged awaited
usage and elapsed label, full report expansion through an actual `ctrl+o`, an
idle empty composer, no implicit model work on resume, and a working new prompt.

### Awaited completion metrics

The original obstacle was ordering. `await_child` returned as soon as the child's
watch channel reported terminal, while reconciled usage reached the UI through
`SubagentEvent::Terminal { usage }`, published from a
task spawned *after* that — and which first awaits the child's event forwarder
(`publish_child_terminal`). Thus the tool row could cement before that event.

Before the completion contract:

```
  supervisor                       UI
  ──────────                       ──
  send_modify(terminal) ──► await_child returns
        │                          └─► delegate ToolResult ─► row CEMENTS
        │                                                     (no usage yet)
        └─ spawn(publish_child_terminal)
                 └─ await forwarder ──► SubagentEvent::Terminal { usage }
                                                        ▲
                                        reconciled spend arrives here
```

The result now carries the confirmed facts itself. `SubagentCompletion` bundles
the outcome with optional `SubagentCompletionMetrics`; the watch publishes the
bundle before `await_child` returns. The delegate adapter retains `id`, `ordinal`
and `outcome`, and adds `reported_input_tokens`, `reported_output_tokens`, and
`elapsed_ms` only for an awaited completion with all three values available.
The CLI displays their token sum and uses the existing elapsed formatter.

The boundary is the supervisor's confirmed terminal write, with no new provider
extension point. `Applied` and `AlreadyApplied` use that write's counters and
end time plus the registration record's persisted start time. Millisecond
precision matches storage. `AlreadyTerminal` and occurrence replay use the
returned durable record, preserving the first committed values after a retry.
No extra post-write query is introduced: presentation metadata must not add a
new persistence failure that retains a child slot.

Historical rows with missing counts or timestamps omit the whole metrics
bundle; their outcome still renders. Malformed optional UI metadata likewise
does not discard the outcome. Live counters are never substituted. A registered
delegate test holds the root event relay full while verifying the returned
37/11 counts and elapsed time against SQLite, so event delivery cannot supply
the values under test. This completion contract is independent of Phase 3's
notice delivery and root deferral.

The completion diff passed `cargo xtask deep`: formatting, workspace Clippy
including benchmark targets, per-crate and workspace tests, mock HTTP and real
terminal suites, profile/benchmark target checks, and the 1,024-case repaint
sweep. The mutation checks below were restored before this gate. The gate also
exposed a shared-log test counting another session's warning; that test now
filters its own session and checks the filter against deliberate foreign noise.

### Double display while a child runs

The state band suppresses its ordinary rows whenever a tool call is in flight,
so the activity rail and the band cannot show the same spinner twice
(`state_band.rs:113-116`). Child rows are exempt and still render.

For `await`, the rail indicates the root tool is pending and the band gives
child status plus the `Alt+j` selection target. The decision is to retain both
roles. The band can disappear under constrained layouts and overlays; removing
the rail solely because the call is `delegate` would remove its liveness
indicator. A future consolidation must match the exact occurrence and prove
that its child row is actually emitted, rather than testing mode or child
existence. That frame-visibility change is outside this completion work.

## Phase 2 — Persistent background count — **SHIPPED**

> **SHIPPED.** Occupied capacity remains visible in Zen and when the status
> segment is hidden, as explicitly selected by the user. One total/capacity
> indicator includes an owned/detached breakdown and names `Alt+j` once.

Before this phase, there was no persistent count. The only count was a cement
notice emitted on cancellation, and only for detached children
(`screen/agent.rs:289-304`).

Put the count in the statusline rather than an ordinary state-band row. Those
rows vanish while a tool call is in flight (`state_band.rs:113-116`). Child rows
are exempt, but their detail can be cropped by the available band height. The
statusline gives occupied capacity a separate, persistent position.

```
  ┌──────────────────────────────────────────────────────────────────────┐
  │ transcript (cement — append-only, native scrollback)                 │
  │   Delegated #1 reviewer · "supervisor review"                        │
  │   Delegated #2 tester   · "lifecycle tests"                          │
  ├──────────────────────────────────────────────────────────────────────┤
  │ live region        ⣾ Reading budget.rs…                              │
  ├──────────────────────────────────────────────────────────────────────┤
  │ state band   ▸ #1 reviewer · working · 14 tools · 2m14s · ctrl+o      │
  │              ◇ #2 tester   · waiting approval · 3 tools · 41s        │
  ├──────────────────────────────────────────────────────────────────────┤
  │ composer     > _                                                     │
  ├──────────────────────────────────────────────────────────────────────┤
  │ status   [build]  3/4 subagents (2 owned, 1 detached) · Alt+j         │
  └──────────────────────────────────────────────────────────────────────┘
                                                    ▲
                        persists while the band yields during tool activity;
                        3/4 shows headroom before ConcurrencyLimit
```

Requirements:

- Show occupied operation-owned and detached counts distinguishably; they have
  different lifetimes and a detached child surviving the turn is the case a user
  most needs to notice.
- Show the concurrency headroom. `MAX_CONCURRENT_CHILDREN = 4`
  (`supervisor.rs:59`) is a hard typed limit, not a queue, so a model's fifth
  `delegate` fails with `ConcurrencyLimit`. A `3/4` reading makes that
  predictable.
- Name the selection key once, so the count is discoverable as an entry point
  rather than decoration.

### Capacity needs a small engine API

The constant is private to `supervisor.rs`, so the "no engine changes" framing
of this phase was wrong. Add a narrow engine-owned accessor — the capacity
belongs to whoever enforces it — and have the CLI read it. Do **not** duplicate
`4` in `pluto-cli`: the error the model receives and the number the user reads
would then be two sources of truth that can drift, which is the case
`AGENTS.md` names in its typed-registry rule.

The capacity ratio must use supervisor ownership, not `ChildView::live()`.
Registration can occupy a slot before its first UI event; a retained finalizer
also occupies one, and confirmed failed retirement releases it without a
terminal event for the UI row. Counting rendered children would invent or hide
headroom on these paths.

`SubagentRuntimeHandle::occupancy()` returns a provider-neutral
`SubagentOccupancySnapshot` with the enforced capacity and the
operation-owned/detached slot counts under the same supervisor lock as
admission. The event-loop controller refreshes that
snapshot at bootstrap and before handling messages/ticks, then passes plain
data into UI state. A changed snapshot requests a redraw even when the root is
idle. The renderer reads its cached snapshot; it performs no service calls or
database queries. Use the existing typed statusline configuration; no new
provider interface or configuration subsystem is added.

Missing runtime support means no occupied slots. Preserve cancellation,
retirement, notice delivery, and persisted transcripts. Test registration and
retained finalization against the actual supervisor, and exercise the runtime
handoff and visibility through production reducer/controller paths.

### Statusline placement does not guarantee persistence

The argument for the statusline over the band was that the band yields during
tool activity. That part holds, but the statusline has suppression policies of
its own and the original claim of persistence was overstated:

- Before this phase, Zen layout dropped ordinary segments. The filter admitted
  a segment only when `layout().shows_status()` was true, with exemptions for
  `StatusLine::Approval` and a pending compaction
  (`components/status.rs:38-50`).
- A user-configured hidden segment was dropped by `is_visible(..)` in the same
  filter.

So a live-child count must either accept being invisible in Zen and when
hidden, or claim an exemption as `Approval` already does. Recommendation:
exempt **only while a child is live**, matching the compaction-pending
precedent — an ambient count has no claim on Zen, but outstanding background
work that the user can cancel does.

**Decision: override only while supervisor slots are occupied.** The user
selected this explicitly. It includes pending registration/finalization rather
than claiming those owners are executing work. Goldens cover Zen and an
explicitly hidden status configuration with occupied and empty snapshots.

### Shipped verification

The supervisor tests block registration writes before children reach their
runner, exercise the actual capacity rejection, and keep checkpoint writes
blocked while asserting retained occupancy. The controller test drives idle
ticks through `handle_ui_message`, including clearing a missing runtime. Four
reviewed goldens cover mixed Transcript/Zen counts, hidden zero occupancy, and
live tool activity.

The real-terminal test launches Pluto with an isolated home, Zen, and
`statusline=[]`. It checks two occupied slots, root cancellation leaving one
detached child, selected-child cancellation leaving zero, provider disconnects,
native scrollback exclusion, no implicit work, and a fresh prompt. Selection
uses durable ordinal order because batched calls can register in either order.

Seven mutations failed their guards and were restored: pending-registration
omission, retained-finalizer omission, both suppression gates, the one-slot
boundary, idle redraw, and ignoring the runtime handoff. The full
`cargo xtask deep` gate passed, including workspace tests, benchmark targets,
and the 1,024-case repaint sweep. The new render state has profiling and
renderer/allocation/instruction workloads; these measure the cached UI path.

## Phase 3 — Push completion for operation-owned children

### Push implementation boundary

The upgrade policy is **backfill**: migration 8 assigns the canonical notice id
to existing spawn rows before the decoder requires it. Migrations 1–7 stay
unchanged. Await remains ineligible; detached delivery keeps its current scope
and wording. Spawn notices describe a durable result reachable by explicit id,
including when the original operation ended in another runtime.

The storage adapter owns raw notice columns, migration SQL, and atomic delivery.
The private runtime bridge exposes an operation-scoped child snapshot and
lifecycle subscription; it does not depend on UI labels or provider protocols.
Subscription and the initial snapshot are captured under the admission lock.
The root runner owns final-answer deferral, retry limits, and per-operation
acknowledgement of persistence failures. The frontend renders the new waiting
state and keeps cancellation, steering, and child approvals available.

Storage eligibility and final-answer deferral ship together. A final answer must
check both live spawn children and terminal pending notices for the current
runtime and operation. Entering persistence failure wakes the root even while
checkpoint writes remain blocked. Reporting a failure does not release its
slot, change notice eligibility, or prevent later recovered delivery. Notice
delivery gets bounded in-turn retries, followed by one failure report; ordinary
history writes failing still use the existing infrastructure-error path.

This change retains the existing durable sweep at every model boundary. The
early-out optimization below remains separate because a local signal cannot
observe notices written by another runtime.

> **PUSH DELIVERY SHIPPED; SWEEP EARLY-OUT PROPOSED.** Spawn children push a
> completion notice. The root defers its final answer until owned children
> finish or a bounded exit applies. The sections below are the design record.
> The foundation commit exposed decoded notice state without changing
> eligibility, migrations, message wording, or runner behavior.

### Foundation boundary

SQLite's private `RawSubagent` carries optional `notice_id` and `notified_at`.
Previously, the decoder validated and discarded both when building
`SubagentRecord`, while delivery separately decoded the timestamp again.
The public `NoticeState` on the durable record now retains that conclusion
and is re-exported through `history`.
The raw columns remain private to the storage adapter. Delivery and page
projection consume the decoder's result with exhaustive matches, and the
parallel timestamp result is removed.

Preserve current eligibility: detached records require a canonical notice id,
while await and spawn records remain ineligible and reject notice metadata.
Pending detached records may be running; delivered records must be terminal
with a notification time at or after completion. Existing typed errors,
atomic delivery, duplicate delivery, and lost-acknowledgement confirmation keep
their behavior. No schema, wire format, provider interface, or configurable
subsystem changes in this commit. Registration and SQL predicates remain
separate constraints that the later eligibility change must test end to end.

### Foundation verification

History tests exercise real registration and read-back for all three modes,
terminal completion, atomic delivery, file-backed reopen, and duplicate
delivery. The existing lost-acknowledgement test also checks the returned enum
before and after reopen. A separate SQLite connection reads `notified_at` so
using completion time in the enum cannot pass by repeating the same decode.
This is store reopen coverage in one process, not a new process restart test.

Corruption tests check missing, mismatched, and malformed detached ids;
notice-id-only and timestamp-only metadata on both owned modes; nonterminal
notifications; and notification before completion. Direct reads must return
`InvalidSubagentRecord`, while pending pages retain failed slots beside healthy
neighbors. Exact timestamp equality remains valid. Five constructor mutations
failed their guards and were restored.

The full repository gate passed. Frontend changes only add `Ineligible` to
existing test fixtures; rendering, input, layout, and profiling workloads do
not change, so the conditional 1,024-case repaint gate is not required here.

Today an operation-owned child's outcome is **pulled**: the model must call
`subagent_result`. If it does not, `close_operation` cancels the child and the
work is destroyed. Detached children are **pushed**: a notice is inserted into
root history at the next model-request boundary.

### Today, end to end

```
  MODEL              ROOT RUNNER            SUPERVISOR          subagents table
  ─────              ───────────            ──────────          ───────────────
  delegate(spawn) ─► ExecutingTools ──────► spawn child ──────► INSERT
                                                │               notice_id = NULL
  ◄── {id, ordinal} ─┤                          │ child task
                     │                          │ (tokio, same process)
  ...parent works... │                          │
                     │                          ▼
                     │                      terminal ─────────► UPDATE status,
                     │                                          outcome
                     │   ┌─ sweep at boundary (runner.rs:3778)
                     │   │  looks for notice_id IS NOT NULL
                     │   └─ finds NOTHING: no notice was ever assigned
                     ▼
  final answer ────► Idle ──► close_and_cancel (runner.rs:4552)
                                  │
                                  └──► child CANCELLED, report destroyed
```

The report exists in the database the whole time. Nothing tells the model to
ask for it, and nothing stops the operation from closing over it.

### Two planes

The event plane already works and is not the problem. Children are
`tokio::spawn`ed tasks in the same process, and the TUI sees them live.

```
  ┌──────────── EVENT PLANE (in-process channels, no DB) ─────────────┐
  │  child task ──watch/mpsc──► supervisor ──broadcast──► TUI         │
  │  supervisor.rs:3111 (view) :3120 (commands)   state band, ctrl+o  │
  └───────────────────────────────────────────────────────────────────┘

  ┌──────────── DURABILITY PLANE (SQLite, transactional) ─────────────┐
  │  child terminal ──► UPDATE status, outcome                       │
  │                                                                  │
  │     ONE TRANSACTION ┌─ append notice to root history             │
  │     (sqlite.rs:2356)└─ UPDATE notified_at                        │
  │                            │                                     │
  │                            ▼                                     │
  │              model's next request reads history ──► model sees it │
  └───────────────────────────────────────────────────────────────────┘
```

The model sees exactly one thing: its conversation, which is durable SQLite.
"Make the model see it" therefore means a transactional history insert, which is
why this is a database row and not a channel message. The two writes must be
atomic or a crash mid-write either loses the notice or delivers it twice.

### Proposed, end to end

```
  MODEL              ROOT RUNNER            SUPERVISOR          subagents table
  ─────              ───────────            ──────────          ───────────────
  delegate(spawn) ─► ExecutingTools ──────► spawn child ──────► INSERT
                                                │               notice_id = SET ① ② ⑦
  ◄── {id, ordinal} ─┤                          │
  ...parent works... │                          ▼
                     │                      terminal ─────────► UPDATE status
                     │                                                 │
                     │  ┌─ sweep at boundary ◄──────────────────────────┘
                     │  │  (already runs here, runner.rs:3778)
                     │  └─ TRANSACTION: insert notice + mark delivered ③ ④ ⑤
                     ▼
  ◄── "child #2 finished (completed). call subagent_result." ───┤
                     │
  subagent_result ──► collects the bounded report from durable rows
                     │
  final answer ────► still children outstanding?
                       │
                       ├── yes ──► AwaitingChildren (new state) ──┐
                       │              actor still serves Esc,     │
                       │              approvals, budget           │
                       │                        ◄─────────────────┘
                       └── no ───► Idle ──► close_and_cancel (nothing to lose)
```

Circled numbers refer to the seven gates below. Gate ⑥ is the post-commit
confirmation path, shown separately below. Registration, decoding, and delivery
must agree, or the row becomes unreadable rather than merely undelivered.

### Eligibility is gated in seven places, not two

An earlier draft of this plan claimed the read path already generalizes because
the sweep query and the partial index use
`AND (mode = 'detached' OR notice_id IS NOT NULL)`
(`sqlite.rs:2466`, `:2480`, and `idx_subagents_pending_notices` in migration 6).
That is true of the **SQL** and false of the layer above it: the Rust decoder
rejects what the SQL would return. Only the ordinal keyset, high-water capture
and the index itself carry over unchanged.

| # | Site before the foundation refactor | Existing eligibility policy |
| --- | --- | --- |
| ① | `sqlite.rs:1129` | `notice_id` assigned only when `mode == Detached` |
| ② | `sqlite.rs:763-770` | `decode_subagent` **errors** on an `Await \| Spawn` row carrying `notice_id` or `notified_at`: "operation-owned record contains completion notice data" |
| ③ | `sqlite.rs:919-921` | page projection returns `CompletionNoticeNotDetached` for any non-detached record |
| ④ | `sqlite.rs:2309-2313` | notice insertion returns `CompletionNoticeNotDetached` |
| ⑤ | `sqlite.rs:2359` | delivery `UPDATE … AND mode = 'detached'` |
| ⑥ | `sqlite.rs:2416` | post-commit confirmation reread requires `record.mode == Detached` |
| ⑦ | `sqlite.rs:744` | the `Detached` arm of the **same match as ②** requires `notice_id == NoticeId::for_subagent(id)` — mandatory, canonical, non-NULL |

Where each sits on the path a notice travels:

```
   registration          every read            delivery at boundary
   ────────────          ──────────            ────────────────────
   assign notice_id ──►  decode_subagent ──►   list page ──► insert ──► mark
         ①                     ②                   ③           ④        ⑤
         │                     │                   │           │        │
   detached only        rejects spawn        detached     detached   detached
                        rows carrying          only         only       only
                        notice data                                     │
                             ▲                                          │
                             │                        commit ack lost ──┤
                             │                                          ▼
                             │                              confirmation reread
                             │                                       ⑥
                             │                                 detached only
                             │                                          │
                             │                             spawn ──► Database error
                             │                             despite a confirmed write
                             │
                             └── this one makes the row UNREADABLE, not just
                                 undelivered. ① without ② corrupts every
                                 later read of that child.
```

Gate ⑥ is the one this plan missed through four review rounds. It fires when
`transaction.commit()` returns an error but the write landed — a lost
acknowledgement. Before the foundation, confirmation required `mode == Detached`
(`sqlite.rs:2412-2419`). Keeping that comparison while broadening eligibility
would report a committed spawn notice as `HistoryError::Database` despite
confirmed read-back. The foundation now confirms `NoticeState::Delivered` and
the validated id instead.

`lost_commit_acknowledgement_is_confirmed_after_reopen` (`history.rs:1713`)
already covers this path, but builds its fixture with
`create_detached_children`. It now checks the enum and exact stored delivery
time; extending eligibility still requires a spawn case in this same test.

Gate 2 makes this a correctness blocker rather than a missing feature. Writing a
`notice_id` onto a `spawn` row while that decoder stands does not merely fail to
deliver — it makes the row **undecodable**, so every later read of that child
fails. Gates 1 and 2 must change together or not at all.

Eligibility must be generalized to `Detached | Spawn` as one predicate, not
widened to "any mode". **`Await` keeps the prohibition**: its outcome is already
returned inline in the tool result, so a notice would deliver the same report
twice. Decoded consumers should use the constructor's typed conclusion;
registration and SQL must independently enforce the same policy. The SQL
literal cannot call a Rust predicate.

**The count is the finding.** This table was written as two gates, corrected to
five, then six, then seven, across five review rounds; ⑦ was found by
`grep -rn 'SubagentMode::Detached'` in under a minute, which is how all of them
should have been found. A plan that enumerates comparison sites is a plan whose
review converges by luck. So the shared predicate is the *minimum* fix, and the
better one is below.

#### Make the invariant unrepresentable instead of re-checking it

These gates independently answer one question — *does this row participate in
completion notices?* — in registration, raw decoding, decoded consumers, and
SQL. A shared Rust predicate leaves its callers responsible for using it and
cannot cover the SQL condition.

The invariant belongs in the type. `decode_subagent` validates notice
consistency once (gates ② and ⑦) and now **returns** that conclusion:

```
  before foundation                  foundation
  ─────────────────                  ──────────
  private RawSubagent {              SubagentRecord {
      notice_id: Option<String>,         mode: SubagentMode,
      notified_at: Option<i64>,          notice: NoticeState,
  }                                  }
       │ decode validates, discards
       ▼                             enum NoticeState {
  SubagentRecord { mode, … }              Ineligible,
  delivery separately decodes             Pending(NoticeId),
  Option<SystemTime> again                Delivered(NoticeId, SystemTime),
                                     }
  decoded consumers check mode       decoded consumers match notice state
```

Gates ③, ④ and ⑥ are now matches on
`NoticeState`, so they *cannot* disagree with the decoder about eligibility —
the question is answered before they see the row. A new mode requires a
decoded-notice eligibility decision at the constructor. Registration and SQL
remain separate constraints, as described below.

This is `AGENTS.md`'s "make illegal states unrepresentable in the type, not in a
comment or a runtime check," and it is the same move `PromptDispatch` makes for
double-submission. It is the shipped first Phase 3 commit: behavior-preserving
and independently testable.

**It does not cover the whole gate set, and the compiler claim must not be
overstated.** `NoticeState` centralizes *decoded* eligibility only. Registration
and the SQL update remain outside the enum's coverage:

| Gate | Covered by `NoticeState`? | Why not |
| --- | --- | --- |
| ② ⑦ | they *become* the constructor | the decoder is where the enum is built |
| ③ ④ ⑥ | yes — exhaustive match | consumers of a decoded record |
| ① | **no** | registration *assigns*; there is no record to decode yet |
| ⑤ | **no** | `mode = 'detached'` is a string literal inside SQL (`sqlite.rs:2358`) |

Plus the two predicates in migration 6 — `idx_subagents_pending_notices` and
the unique index — which are schema, not code.

```
      ┌─────────────── compiler can enforce ───────────────┐
      │   decode ──► NoticeState ──► ③ ④ ⑥ exhaustive      │
      └────────────────────────────────────────────────────┘

      ┌──────────── only integration tests can ────────────┐
      │   ① registration assignment                        │
      │   ⑤ UPDATE … mode = 'detached'   (SQL literal)     │
      │     migration predicates + partial index           │
      └────────────────────────────────────────────────────┘
```

So the refactor shrinks the review surface; it does not close it. The SQL
literal at ⑤ and the registration assignment at ① still need tests that write a
`spawn` row, deliver its notice, and read back `notified_at` — exactly the
"insertion and read-back" discipline below, which an exhaustive match cannot
substitute for.

Registration must be tested through **actual history insertion and read-back**,
not by asserting the assignment. Gate 2 is precisely the defect an
assignment-only test cannot see.

#### Existing `spawn` rows need an explicit upgrade contract

Registration assigns `notice_id` only for detached children (`sqlite.rs:1129`),
so every `spawn` row already in a user's database carries NULL. Gate ② is
currently symmetric about this: it rejects an `Await | Spawn` row that *has*
notice data. Generalizing eligibility inverts that check for `Spawn`, and if the
inverted form is written as detached-style mandatory validation — "a notice-
eligible row must have a `notice_id`" — then **valid historical rows become
unreadable**, which is gate ② failing in the opposite direction.

```
  before:   spawn + notice_id present  ──► decode error
  after:    spawn + notice_id NULL     ──► decode error   ← same bug, mirrored
```

Gate ⑦ is that mandatory validation, and it sits in the **same `match mode`** as
gate ②, as its sibling arm:

```
  match mode {
      SubagentMode::Detached            => { notice_id MUST == canonical }  ⑦
      SubagentMode::Await | ::Spawn      => { notice_id MUST be NULL      }  ②
  }
```

This is the trap. "Generalize eligibility to `Detached | Spawn`" reads naturally
as *move `Spawn` into the first arm* — a two-token edit that compiles, passes
every fresh-database test, and makes **every pre-existing `spawn` row
undecodable** on the first read after upgrade.

The precise hazard is **enforcing the new invariant without migrating the rows
it applies to**, so whether a third arm is needed follows from the migration
choice rather than standing on its own:

| Migration choice | Arm structure | Safe? |
| --- | --- | --- |
| Backfill completed | `Detached \| Spawn` share mandatory validation | yes — no legacy NULL remains to reject |
| Legacy NULL | `Spawn` needs its **own third arm** accepting NULL | yes |
| Either invariant, **no** migration | `Detached \| Spawn` share mandatory validation | **no** — every legacy row becomes undecodable |

So the two-token edit is correct *if and only if* the backfill lands with it, in
the same migration, and is verified to have completed. It is the combination
that is dangerous, not the arm reassignment by itself. Whichever is chosen, the
ordering constraint is the thing to state in the diff.

Pick one and state it in the migration:

| Option | Behavior | Cost |
| --- | --- | --- |
| **Backfill** (migration 8) | assign canonical `NoticeId::for_subagent` to every existing `spawn` row | historical children of dead operations become notice-eligible and deliver on next prompt |
| **Legacy NULL** | `Spawn` accepts NULL `notice_id` as "registered before push existed"; mandatory only when non-NULL is expected at insertion time | one permitted asymmetry in the decoder, documented at the gate |

**Backfill has the stronger precedent, and it is in the notice migration
itself.** Migration 6 already did exactly this for detached rows:

```sql
UPDATE subagents
   SET notice_id = 'notice_' || id
 WHERE mode = 'detached' AND notice_id IS NULL;
```

That string is `NoticeId::for_subagent` verbatim — `NOTICE_ID_PREFIX` is
`"notice_"` and the constructor is `format!("{NOTICE_ID_PREFIX}{id}")`
(`identity.rs:17`, `:229-231`). So the backfill is four lines of SQL, needs no
decoder asymmetry, and keeps gate ⑦ mandatory for both modes — which is the
version that cannot drift.

Legacy NULL buys one thing and costs one thing. It avoids making historical
children of dead operations notice-eligible, so the next prompt in a resumed
session is not handed notices naming operations that ended in a previous
process — the wording problem decision 6 flags. It costs a permitted NULL in the
decoder, which is precisely the asymmetry that produced gates ② and ⑦ pointing
opposite directions in the first place.

This is a judgment call and it should be made explicitly rather than defaulted:

- Choose **backfill** to keep the invariant uniform, and handle the dead-operation
  notices with decision 7's informational wording.
- Choose **legacy NULL** to keep resumed sessions quiet, and accept a documented
  third decoder arm.

An earlier draft recommended legacy NULL citing migration 7 (`runtime_key`,
"Rows written before this migration keep a NULL key"). That precedent is real
but weaker: `runtime_key` had no canonical value derivable from existing
columns, so NULL was the only option. `notice_id` does have one, which is why
migration 6 could backfill and migration 7 could not.

This must be tested by **upgrading an existing database**: register `spawn`
children against the pre-migration schema, apply the migration, reopen, and
assert every row still decodes and lists. Testing fresh registration on a new
database cannot see this defect, because a fresh database has no NULL rows.

Once eligibility is consistent, children that finish mid-turn need **no runner
change**: delivery already runs at every model-request boundary, including the
`ExecutingTools → AwaitingLlm` transition on tool completion
(`runner.rs:3778`).

### The last-request case

A child that finishes after the model's final answer has no boundary to be
delivered into. The turn must not go idle while delivery is still owed; it must
issue one more request instead.

The precedent is in the file: steering already redirects
`Idle → AwaitingLlm` when there is something pending
(`runner.rs:4223-4226`). This is the same move for a different reason.

This absorbs what an earlier draft listed as a separate precondition. Pushing a
notice is useless without a boundary to push into, so final-answer deferral is
not a later step — it is this step.

#### The guard needs two checks, not one

Two earlier drafts of this plan each got this wrong in opposite directions.
Keying only on an undelivered notice misses a still-running child; keying only
on live children misses a finished one. Both checks are required, because the
two conditions are disjoint:

```
  child state          in state.children?   has deliverable notice?   guard must
  ─────────────────────────────────────────────────────────────────────────────
  running                    yes                    no  (excluded)    WAIT
  cancelling                 yes                    no  (excluded)    WAIT
  terminal, undelivered      NO  (removed)          yes                DELIVER
  terminal, delivered        no                     no                 proceed
  finalization_failed        yes (owner retained)   no  (excluded)     see below
```

- A **running** child has no notice row the sweep can see: the query and the
  index both exclude `status IN ('running', 'cancelling',
  'finalization_failed')` (`sqlite.rs:2466`, `:2480`, migration 6).
- A **completed** child has already left the live map. `state.children.remove`
  runs at three sites (`supervisor.rs:1881`, `:2329`, `:2812`), so by the time
  its notice is deliverable it is no longer live.

So the predicate is:

```
   defer  ⟺  (live operation-owned children exist)    → wait for them
          ∨  (undelivered terminal notice exists)     → deliver, then continue
```

#### The second check must be scoped; the existing query is session-wide

The notice query keys only on `parent_session_id` (`sqlite.rs:2466`, `:2480`).
It is already the right scope for *delivery* — a session-wide sweep is what the
detached mechanism needs. It is the wrong scope for *deferral*. Reusing it
directly as the second check would make the turn wait on notices that have
nothing to do with this operation:

```
                      session-wide notice query
                                 │
            ┌────────────────────┼────────────────────┐
            ▼                    ▼                    ▼
   detached notice      spawn notice from      spawn notice from
                        a PRIOR operation      THIS operation
            │                    │                    │
       deliver only         deliver only         deliver AND defer
            │                    │                    │
            └── must NOT extend this turn ────┘        │
                "detached is unchanged" depends         │
                on this distinction                     ▼
                                              the only deferral case
```

Deferring on a detached notice directly contradicts decision 1 below
("`detached` is unchanged"): a detached child is precisely the one whose
completion must *not* hold a turn open, since it outlives the operation. A
prior-operation `spawn` notice is the same class of mistake — after a restart it
names a dead operation, which decision 7 already says to deliver as
informational.

So the two uses need different predicates over the same rows:

| Use | Scope | Keyed on |
| --- | --- | --- |
| Delivery sweep | session-wide, all eligible modes | `parent_session_id` (unchanged) |
| Deferral check | this operation only | `mode = 'spawn'` **and** current `RuntimeKey` **and** current `OperationId` |

`RuntimeKey` is required in addition to `OperationId` for the reason it was
introduced in the collection work: `OperationId` is process-local `op-N` and
aliases across restarts, so operation scoping alone would match a previous
process's rows.

Required tests: a **detached** notice arriving during the final request,
asserting it is delivered and the turn does **not** defer; and a historical
`spawn` notice from a prior runtime, asserting the same. Both must assert
delivery happened — a test that only asserts "no deferral" also passes if the
notice was dropped.

#### Root waiting is a new state, not the `await` mechanism

A further earlier draft proposed reusing `subscribe_waiter` and `set_waiting`.
That was wrong about what those give. They are **tool-scoped**: they live inside
`await_child`, which runs inside an in-flight `delegate` tool call, and they
provide activity accounting — `set_waiting(true)` excludes only the suspended
wait from active root work (`budget.rs:473-475`). They are not a completion
notification, and they do not suspend a root whose tools have all finished.

Deferral needs an explicit root state. The FSM has five today — `Idle`,
`AwaitingLlm`, `ExecutingTools`, `AwaitingApproval`, `Faulted` — and
`AwaitingApproval` is the precedent to follow: a state in which the root is
suspended while the actor loop keeps servicing input. Add `AwaitingChildren`
with the same property.

Required of the new state:

- **Subscribe before checking completion.** Register for child-completion
  wakeups first, then evaluate the two-part guard. Checking first and
  subscribing second has a lost-wakeup window by construction — a child that
  finishes in between leaves the root parked with nothing to wake it.
- **The actor keeps processing.** Cancellation and approvals must still be
  serviced while waiting. A user pressing `Esc` must end the turn, the per-child
  `Esc` path (`state.rs:485-491`) must keep working, and a child's pending
  approval must still reach the modal — a child blocked on approval is a child
  the root would otherwise wait on forever.
- **Steering must be applied, not merely accepted.** Responsiveness is not
  enough here, and this is the requirement an earlier draft of this list missed.
  `handle_control` only *queues* a steer (`runner.rs:3191`); it is applied at
  specific transitions via `apply_pending_steers` (`runner.rs:2602`). An actor
  that stays responsive while deferring would therefore accept a correction and
  hold it until every child finished:

  ```
    user types correction ──► handle_control ──► pending_steers.push_back()
                                                        │
                                  AwaitingChildren ──────┘  (no steer boundary)
                                                        │
                        children finish ──► apply_pending_steers ──► applied
                                            ← minutes later →
  ```

  That is the **same steering dead zone** that motivated reconsidering `await`
  (Phase 5), reintroduced by the state meant to replace it. `AwaitingChildren`
  must define a transition that applies a queued steer and resumes the root
  request rather than waiting out the children. Deferral exists to collect
  outcomes, and a user correction can make those outcomes irrelevant — the steer
  must be able to pre-empt the wait.

  Test it **while a child remains blocked**: a test in which the child finishes
  promptly passes on the child's completion, not on the steer transition.
- **Budget still applies.** If the budget cannot fund the extra request, the
  budget stop wins: cancel outstanding children with a recorded reason, leave
  `notified_at` NULL, and do not deadlock the turn.

#### Bounded exit when child finalization fails

A child whose result cannot be persisted enters the checkpoint retry phase, and
that loop is **unbounded by design**: on an error it logs "could not confirm
failed subagent finalization; retaining owner" and sets
`phase = FinalizationRetryPhase::Checkpoint(source)` again, with no attempt
counter (`supervisor.rs:2097-2141`). Only `Marked | AlreadyTerminal | Missing`
reaches `retire_failed_child_owner` and removes the child. `TerminalAttempt` is
capped at `MAX_FINALIZATION_ATTEMPTS = 8` (`supervisor.rs:70`); the checkpoint
phase after it is not.

That cap was a deliberate earlier decision — a slot must not be released before
durable confirmation — and it is correct for slots. It makes "live children" an
unsafe wait predicate: a child stuck retrying a checkpoint against a failing
database would hold the root turn open forever.

The root must therefore **not** wait on a child in the finalization-failed
retry phase. Treat it as terminal for waiting purposes, surface it to the model
as a per-child persistence failure rather than a fabricated outcome, and let the
supervisor keep retrying in the background.

Three contracts make that safe. Missing any one of them turns the bounded exit
into a hang or a loop.

##### (a) Entering persistence failure must wake a waiting root

The exit condition above is unreachable without a signal that triggers its
evaluation. Entering checkpoint retry does **not** retire the owner:
`set_child_cleanup` updates the child's own `view_tx` and publishes a
`SubagentEvent::Cleanup` (`supervisor.rs:2726-2739`), but it does not remove the
child from `state.children` and raises no supervisor-level retirement. A root
whose wakeup is keyed on retirement would therefore never be woken, and would
wait forever on a child that is never coming back.

Lifecycle wakeups must cover **entry into persistence failure**, not only
completion and retirement. Enumerate the transitions that wake a waiting root
explicitly rather than assuming retirement covers them.

Test the transition **while the root is already waiting and checkpoint writes
remain blocked** — a wakeup that only works when the checkpoint eventually
succeeds is not a wakeup, it is a race that usually resolves.

##### (b) A reported failure must not be reported again

The retained owner stays in `state.children` by design, so the live-children
check sees it on the *next* final answer too, and defers again. Without
acknowledgement the turn re-enters deferral and re-reports the same failure
indefinitely:

```
  final answer ──► live child (failed, retained) ──► defer ──► report ──► AwaitingLlm
        ▲                                                                      │
        └──────────────────────── model answers again ◄─────────────────────────┘
                              same failure, same continuation, forever
```

Track reported failures **per operation** and exclude them from further
deferral, **without releasing their slots** — the slot must still await durable
confirmation, which is the invariant the unbounded checkpoint retry exists to
protect. Reported-ness and slot ownership are separate facts and must be stored
separately.

This is the same reasoning already applied to notices in the decisions list
below: a model that ignores a delivery must not be re-forced on it. It applies
to failures for the same reason.

Test **two successive final answers against the same retained failure**,
asserting the second does not defer and does not re-report.

##### (c) Reporting must not foreclose later delivery

An earlier draft of this section said such a child "can never produce a
notice." That is wrong, and the qualification matters. The exclusion holds only
**while the status remains `finalization_failed`**. Two paths can move it:

- the capped `TerminalAttempt` retries can still succeed, and
- resume reconciliation writes a durable terminal `Failed` outcome via
  `finish_subagent` (`history.rs:438-452`),

and `'failed'` **is** in the delivery status set
(`'completed','cancelled','killed','failed','budget_exhausted'`), so the row
becomes notice-eligible once it lands.

So reporting a persistence failure is a statement about *this* operation's
deferral, not a permanent verdict on the child. It must not clear `notice_id`,
must not set `notified_at`, and must not mark the child ineligible. A later
process — or a later turn in this one — must still deliver the recovered
outcome.

```
  finalization_failed ──┬── TerminalAttempt succeeds ────┐
                        │                               ▼
                        └── resume reconciliation ──► status = 'failed'
                            (history.rs:438-452)         │
                                                         ▼
                                            notice-eligible again; delivered
                                            at a later boundary

  reporting it to the model in this operation must leave this path intact
```

##### (d) Notice *delivery* failure needs its own bounded exit

Subsections (a)–(c) cover a child that cannot reach a terminal state. A
different failure sits one step later: the child retired cleanly, its notice row
is eligible, and **inserting the notice fails**. That failure is currently
logged and swallowed. `deliver_pending_completion_notices` returns `()`; an
`Err` from `insert_completion_notice` increments a local `failures` counter,
emits a `tracing::warn!` and a Progress string saying slots "will be retried"
(`runner.rs:1872-1886`), and the sweep resets to retry at a later boundary.

That is correct behavior for today's **pull** model, where no one is waiting.
Under deferral it reproduces subsection (b)'s loop with no child left to break
it:

```
  final answer ──► undelivered notice exists ──► defer
                                                   │
                                                   ▼
                                          attempt delivery ──► Err (swallowed)
                                                   │
                                     still undelivered; child already retired,
                                     so NO further child wakeup can arrive
                                                   │
                                                   ▼
                                              AwaitingLlm ──► model answers
                                                   │
                                                   └──────────► defer again …
```

Subsection (a)'s wakeup does not help here and neither does (b)'s reported-
failure set: (a) fires on a child entering persistence failure, and this child
has already retired; (b) is keyed on retained owners in `state.children`, and
this child is gone from it. The only thing holding the turn open is a durable
row the root cannot write past.

Required:

1. **`deliver_pending_completion_notices` must return a delivery outcome.** The
   root cannot make a bounded decision on information the function discards. A
   caller needs at least: delivered some, nothing pending, or could not confirm
   delivery for *N* slots.
2. **Bounded retry, then report.** Cap in-turn delivery attempts, then exit
   deferral and tell the model the notice could not be delivered. Reuse
   subsection (b)'s per-operation reported set, keyed by `notice_id` rather than
   by child — the child is no longer in the live map to key on.
3. **Do not fabricate delivery.** Exiting must not set `notified_at` or clear
   `notice_id`. Subsection (c)'s constraint applies unchanged: the row stays
   eligible, and a later boundary or a later process delivers it.

Test with **notice transactions blocked while ordinary history writes still
succeed**. A test that fails all writes does not cover this: the turn would also
fail to persist the assistant message, so it exits through a different path and
the deferral loop is never reached. The failure must be narrow enough that the
turn is otherwise healthy.

Deferral then has a bounded exit on every path:

```
  AwaitingChildren
        │
        ├── all children terminal + notices delivered ──────► AwaitingLlm
        ├── remaining children all finalization_failed ─────► AwaitingLlm
        │        (reported once per operation, slots retained,
        │         later delivery path preserved)
        ├── notice delivery unconfirmed after N attempts ───► AwaitingLlm
        │        (reported once per notice_id, row left
        │         eligible for a later boundary)
        ├── user cancels ──────────────────────────────────► cancel + Idle
        └── budget exhausted ──────────────────────────────► stop + Idle
```

Required tests:

- A child finishing strictly **after** the parent's final answer, asserting the
  child is not cancelled, the notice is delivered, and the model gets one more
  request.
- A child **already terminal and removed from the live map** with an undelivered
  notice, asserting the turn still defers. This is the case the live-children
  check alone misses.
- A child finishing **during** the window between subscribing and evaluating the
  guard, asserting neither a lost wakeup nor a permanent wait.
- A child **entering** the finalization-failed retry phase while the root is
  already waiting **and checkpoint writes stay blocked**, asserting the root is
  woken and exits deferral. A test in which the checkpoint eventually succeeds
  does not cover this; it passes on the recovery, not on the wakeup.
- **Two successive final answers** against the same retained failure, asserting
  the second neither defers nor re-reports, and that the slot is still held.
- A finalization-failed child whose status **later recovers** to terminal
  `Failed`, asserting its notice is still delivered at a later boundary — that
  reporting it once did not clear `notice_id`, set `notified_at`, or mark it
  permanently ineligible.
- A child **requesting approval** during deferral, asserting the modal still
  receives it and the root does not wait forever on a child that cannot proceed.
- Cancellation during deferral, asserting the turn ends and children are
  cancelled with a recorded reason.
- Budget exhaustion during deferral, asserting the budget stop wins and
  `notified_at` stays NULL.
- **Notice insertion blocked** while ordinary history writes succeed, asserting
  the turn exits deferral after a bounded number of attempts, reports once, and
  leaves `notified_at` NULL and `notice_id` intact.
- A **detached** notice and a **prior-runtime `spawn`** notice arriving during
  the final request, asserting both are delivered and neither defers the turn.
- An **existing database** carrying `spawn` rows with NULL `notice_id`, upgraded
  and reopened, asserting every row still decodes and lists.

#### `AwaitingChildren` needs a restart recovery contract

The new state is persisted like the other four, so a process that dies while
deferring leaves it on disk, and two places decide what a restored state means.
Both match `AgentState` exhaustively, so adding a variant is a compile error at
each — which is the convention working, but the compiler only forces a decision,
it does not make one:

```
  process A                          process B (restart)
  ─────────                          ───────────────────
  AwaitingChildren persisted         get_state → AwaitingChildren
        │                                   │
        │ children are tokio tasks          ├─ history.rs:337-344  → active?
        │ in process A — they die           │     finalize_interruption
        │ with it                           │
        ▼                                   ├─ history.rs:525-532  → unresolved
  process exits                             │     unresolved_calls: none
                                            │
                                            ├─ reconcile_subagents
                                            │     orphans → terminal Failed
                                            │     (history.rs:438-452)
                                            │
                                            └─ runner bootstrap
                                                  MUST NOT resume the deferred
                                                  request
```

The contract:

- **Normalize to `Idle`.** The children were `tokio::spawn`'d tasks in the dead
  process; nothing is live to wait for, so the state is not recoverable as
  itself. Treat it as `active` for interruption accounting and record the
  interruption with `InterruptionCause::ProcessEnded`, like the other active
  states.
- **No unresolved calls.** `unresolved_calls` must return empty for it. The
  deferral happens *after* every tool call resolved, so there is no
  `tool_call_id` owed a result — returning a call id here would corrupt the
  message sequence the provider requires.
- **Reconciliation produces the notices.** `reconcile_subagents` already writes
  terminal `Failed` for orphans, which makes them notice-eligible, so the
  recovered outcomes deliver at the next prompt boundary with no extra
  machinery. This is the same path subsection (c) relies on.
- **No provider request before a new prompt.** The deferred request must not be
  reissued on restore. A restored session that immediately contacts the model
  spends tokens the user did not ask for, on a turn whose children no longer
  exist.

Test this across **two processes**: defer in the first, drop it, reopen, and
assert the transcript restores, the state normalizes, children are reconciled to
terminal, no provider request is issued until a new prompt arrives, and the
notices then deliver on that prompt. A single-process test that calls the
normalization function directly asserts the predicate, not the boundary the bug
crosses — write both and say which is which.

### Decisions this phase must settle

1. **Scope.** Operation-owned `spawn` only. `await` needs nothing — its outcome
   is already inline. `detached` is unchanged, which is a constraint on the
   deferral predicate and not only on eligibility: see "The second check must be
   scoped".
2. **Payload is a pointer, not the report.** Follow the detached precedent: id,
   ordinal, title, terminal status, and an instruction to collect. The body
   stays in the durable result. This keeps the notice bounded and avoids
   double-delivering a report the model may also collect.
3. **Termination.** `notified_at`, the unique index on `notice_id`,
   `MAX_COMPLETION_NOTICE_PAGE_SIZE` and `completion_notice_boundary_remaining`
   already bound per-boundary delivery. State and test why a model that ignores
   a notice cannot be re-forced on the same notice.
4. **Budget collision.** If the forced request has no budget left, the budget
   stop wins: cancel with a recorded reason and leave `notified_at` NULL so a
   resumed session still delivers. The turn must not deadlock.
5. **The `finalization_failed` hole.** The index excludes that status, so a child
   whose result could not be persisted produces no notice *while it holds that
   status*. That is correct — never present a fabricated terminal outcome — but
   it means push is not a total guarantee. Say so, point at the checkpoint-retry
   path, and keep the recovery path of subsection (c) intact.
6. **Wording.** An operation-owned notice must not instruct the model to collect
   from a closed operation. The detached wording states the child survives,
   which is false here.
7. **Resume.** An undelivered operation-owned notice after restart names a dead
   operation. Deliver it as informational; the durable result is still reachable
   by explicit id.

### Sweep early-out

The sweep issues a SQL query at every model-request boundary. The only guards
are `one_run.is_some()` and `boundary_remaining == 0`
(`runner.rs:1744-1754`), so a session that has never spawned a child still pays
a query per boundary.

The supervisor already knows when a child reached a terminal state, so an
in-memory signal can gate the query. **A naive flag regresses detached
delivery**, and this optimization must not ship without the three properties
below:

1. **Initial durable probe.** A fresh supervisor's signal starts empty while
   SQLite may already hold undelivered notices — a detached child that completed
   after the previous process exited is exactly the case the notice mechanism
   exists for. Gating on an empty in-memory flag would never deliver it. The
   signal must start pessimistic, or be seeded by one durable probe per root
   session before it is trusted.
2. **Generation-based invalidation.** Clearing the flag after a sweep loses a
   completion that arrived *during* that sweep. Carry a generation counter:
   record the generation observed when the sweep began and clear only if it has
   not advanced, otherwise re-run. A bare boolean cleared after the query has a
   lost-wakeup window by construction.
3. **Retry after storage errors.** A failed sweep must leave the signal set. A
   transient SQLite error must not be indistinguishable from "nothing pending"
   and silently retire a notice.
4. **Cross-runtime invalidation, which a local counter cannot provide.**
   Properties 1 and 2 both assume this supervisor is the only writer. It is not.
   The collection design states that `operation_id` "can alias when a new
   process allocates the same number, **including while two runtimes address the
   same root session**" (`SUBAGENT_RESULT_COLLECTION.md:155-157`), and it
   explicitly *rejected* the alternative that "depends on an exclusivity
   guarantee that process-local `OperationId` does not provide" (`:171-173`).
   Concurrent runtimes over one root are a designed-for case, not an edge case.

   A process-local generation counter is therefore blind by construction:

   ```
     runtime A                          runtime B
     ─────────                          ─────────
     durable probe ──► nothing pending
     generation = 7
                                        child completes
                                        writes notice row ──► SQLite
                                        (A's generation stays 7)
     boundary ──► generation unchanged
              ──► skip query  ✗         notice sits undelivered
     boundary ──► skip query  ✗                  …
     boundary ──► skip query  ✗          indefinitely
   ```

   This is worse than the lost-wakeup window in property 2, which is bounded by
   the next completion *this* supervisor observes. Here nothing local ever
   changes, so the early-out holds forever and the notice is never delivered.

   Pick one before adopting the optimization: keep **periodic** durable probing
   so the skip is bounded in time rather than by local events; introduce
   **shared** invalidation that a second runtime can signal; or establish
   **enforced exclusive ownership** of a root — which the collection design
   declined to assume, so it would be new work with its own failure modes.

The optimization is independent of the rest of Phase 3 and can land first, but
it is a **behavioral** change to shipped detached delivery, not a pure
performance change. It needs a test that a notice written by a previous process
is delivered by a fresh supervisor, and a mutation that clears the signal
unconditionally after a sweep and is caught by a concurrent-completion test.

## Phase 4 — Switchable child session view — **SHIPPED**

> **SHIPPED.** `Alt+o` opens the selected child's full session in a volatile
> overlay. The sections below are the design record.

### Implementation boundary

The framework does not change. The view renders through `Region::Palette`,
the only region where `is_volatile_overlay()` is true. `plan_handoff.rs`
already renders a non-palette modal this way. Covered appends and absolute
restore on close therefore take the driver paths the palette already
exercises. A rename to a neutral `Region::Overlay` is a separate refactor.

The view is a new `OverlayState::ChildSession`. Two hard cases follow from
that structure:

- `Esc` MUST close the view and MUST NOT cancel the child. Every key reaches
  the front overlay before the global chords in `reduce_key`.
- An approval MUST stack above the view. `Priority::Approval` outranks
  `Priority::Overlay`, so a root or child approval renders and takes keys
  first. The view returns when the approval resolves.

Input:

| Key | Where | Effect |
| --- | --- | --- |
| `Alt+o` | a child is selected | open the view on it |
| `Esc` | view | close |
| `Alt+j` / `Alt+k` | view | switch to the next or previous child |
| `↑` `↓` `PgUp` `PgDn` | view | scroll |
| `End` | view | follow the newest output again |
| `Ctrl+o` | view | expand the child's latest clipped block, as in the root transcript, and scroll to the expansion's first row |

The view MUST NOT offer child cancellation. `Ctrl+c` is the global exit
gesture and is handled before modals. Closing and pressing `Esc` stays the one
cancel path. The child's live rows MUST NOT advertise the root's `Esc` or
`Ctrl+R` chords, which do not act on the child here.

A child's first finished status settles its transcript. Calls still running
settle as cancelled first: the engine saves their cancellation without
emitting a result, and the relay delivers a child's events in sequence, so no
result can follow the terminal event. Held batch results and the live region
then cement and become expandable. No later event would.

Lifecycle facts that no saved message records, such as a failed result save
or a result still pending recovery, live beside the transcript, not in it. A
history load MUST NOT remove them. A pending recovery clears when cleanup
finalizes or the child finishes.

A child's rows keep their own clocks. The model wait counts from the child's
last event, and a phase counts from when its live region last changed kind,
never from the child's start. Child animation advances on every tick while a
child is live, and such a tick redraws, because the root turn's tick stops
when the root goes idle.

Layout: while the view is front, root live rows are not rendered. The view
gets every row the composer and status line leave. Root cement still arrives
and takes the covered-append path. Opening or switching MUST request
`LoadSubagentTranscript` for the shown child, as `Ctrl+o` does. The view MUST
show "… older child output omitted …" when the child dropped history.

The view shows the screen's child selection. Switching wraps and never clears
it, so the view always has a child to show. A scrolled view is anchored to a
row of a retained item. New output and eviction of older items MUST NOT move
it; only a view that follows the newest output moves. Every frame, including
a resize preview, rebinds the anchor to the item holding its top row, so live
rows that later cement keep their place. An anchor at or past the newest
output resumes following. An anchor whose own item was evicted between two
frames shows the oldest retained row. A history load replaces every item, so
a scrolled view keeps its distance from the newest output across it.

Each load carries a request generation. A completion for anything but the
child's current generation MUST be discarded, success or failure. A newer
load request or an already-reduced child presentation event advances that
generation. This preserves newer live output when an older snapshot arrives;
the user can reopen the view to request durable history again after events
settle.

An accepted history load MUST replace the live state it already holds. The
engine saves each tool result before emitting it, each assistant message before
dispatching its calls, and each steer before `SteerApplied`. A finished
child's history is therefore complete. The child view cements its live region
on `SteerApplied`, so live text never spans a steer. A running child keeps
only its running calls and any streamed text not yet saved. A compact rail
appends each request's reasoning, so only the saved reasoning of requests
whose calls the rail holds is removed, as a prefix. A request that saved
answer text closed the rail its reasoning streamed into, so it owns none. A
prefix that does not match is kept whole. Events queued but not yet reduced
when the load lands are not reconciled, so the same event can still appear in
both the snapshot and the later stream; fixing that needs sequence ids on both
sides.

Replay sees the whole history and keeps the newest 64 blocks, so a result
keeps the name and arguments of a declaration older than that window.

Failure modes and their guards:

| Failure | Guard |
| --- | --- |
| a hidden row evicted into scrollback by root cement | `repaint_invariants` steps that fill, scroll, and close the view during root cement |
| `Esc` cancels the viewed child | reducer test and a tmux test through real key routing |
| an approval delivered to the hidden view | reducer test of modal precedence |
| a truncated child transcript reads as complete | golden with the omitted marker |
| the view pushes its own header off screen | layout test across every height from 4 to 40 |
| a view row wider than the terminal | `regression_seeds` width sweep from 1 to 40 columns |
| new output moves a scrolled view | view test that scrolls, appends, and compares the visible rows, below and at the 96-item retention cap |
| a fetched snapshot erases a child event already reduced after its request | reducer tests for text, tool result, steer, and terminal settlement; terminal regression seed |
| a loaded history repeats live output | reducer tests for a finished child, a running batch in both detail levels, and a saved versus streaming answer |
| a loaded history erases unsaved reasoning | reducer tests with reasoning from the request after a settled call, in both detail levels, and with a thought repeated after a mutation or an answer closed its rail |
| a loaded history repeats an answer saved before a steer | reducer test in both detail levels |
| a resize preview leaves scrolling on the old height | reducer test that shrinks the view and pages once |
| cemented live rows lose their anchor when the item above is evicted | `child_session` unit test |
| a clipped block offers a key the view swallows | reducer test that expands with `Ctrl+o` in both detail levels |
| an expansion lands off screen beneath a long live answer | reducer test in both detail levels at 14 and 24 rows |
| a finished child keeps live work that cannot be expanded | reducer test with an unfinished batch in both detail levels |
| a child's live rows advertise root chords | reducer tests on the view's live reasoning and the panel's model wait |
| a reload moves a scrolled view | reducer tests for a scrolled and a following view |
| a load erases a lifecycle notice | reducer tests for a failed save and a restored pending recovery, in the view and the panel |
| a stopped child's running call stays pending | reducer test with a half-settled batch in both detail levels |
| an older load overwrites a newer one | reducer test with a stale failure and a stale success |
| fresh child output reads as a long model wait | reducer test that ages the child's clocks, with a silent control |
| a child freezes when the root goes idle | reducer test on tick and redraw; profile workload counts changed idle frames |
| a child's edit preparation inherits earlier animation time | reducer test after 300 ticks in both detail levels, with a redraft and a later preparation |
| a bounded replay loses tool names declared before its window | reducer test in both detail levels; boundary test at 64 and 65 blocks |

The sweep passes with the view's rows in `Region::Live` too. Bounded to the
viewport, either region keeps the scrollback invariants. `Region::Palette` is
kept because the framework documents it as the region for viewport-filling
chrome, not because a test distinguishes the two.

### What exists

The data layer is already there. Each child owns a `Transcript` fed live by
`SubagentEvent::Inner` (`screen/subagents.rs:536-551`), retained to 96 items /
256 KiB / 32 KiB live text (`:25-27`). A retired child's transcript is restored
from durable history via `LoadSubagentTranscript`. Selection cycles with
`Alt+j` / `Alt+k` and `Ctrl+o` toggles inspection (`state.rs:522-547`).

What is missing is a view. The inspection panel is capped at
`MAX_PANEL_ROWS = 10` with `MAX_HISTORY_ROWS = 5`
(`components/subagent.rs:11-12`), has no scrolling, and competes with the root
transcript for vertical space. So the work here is rendering and input routing,
not plumbing.

### Why not the alternate screen

`inline_frame_never_sets_vt100_soft_wrap_or_enters_alternate_screen`
(`regression_seeds.rs:1476`) pins it off deliberately, and the planner swap is
only anticipated, not built (`frame.rs:23`).

### Recommended approach: a volatile overlay region

`Region::is_volatile_overlay` already describes exactly the needed property —
"transient chrome that can fill the viewport and push cemented transcript rows
into native scrollback. Closing one must restore the visible history absolutely"
(`pluto-tui/src/render.rs:212-231`). `Palette` is currently the only such
region. A child session view is a second one.

The match is exhaustive on purpose so that a new region must answer the question
there rather than inherit `false` and silently take the relative repaint path.

```
  ── closed ───────────────────────┐   ── open (overlay fills viewport) ──────┐
  │ cement: root transcript        │   │┌─ #2 reviewer ── working · 2m14s ──┐ │
  │   Delegated #1 reviewer        │   ││ Read supervisor.rs                │ │
  │   Delegated #2 tester          │   ││ Searched "FinalizationRetryPhase" │ │
  ├────────────────────────────────┤   ││ ⣾ Reading budget.rs…              │ │
  │ live: ⣾ Reading budget.rs…     │ ─►││   … older child output omitted …  │ │
  ├────────────────────────────────┤   │└───────────────────────────────────┘ │
  │ band: ▸ #1  ◇ #2               │   │ esc close · alt+j/k switch           │
  ├────────────────────────────────┤   │ ctrl+c cancel child                  │
  │ composer / status              │   ├──────────────────────────────────────┤
  └────────────────────────────────┘   │ composer / status                    │
                                       └──────────────────────────────────────┘

  on close: restore visible history ABSOLUTELY — there is no relative tail
            left on screen to rewind over (render.rs:212-231)
```

The data it renders already exists. Nothing new is plumbed:

```
  child task ──SubagentEvent::Inner──► ChildView::transcript  (live, 96 items)
                                              │
  retired child ──LoadSubagentTranscript──────┤  (durable history)
                                              ▼
                                        overlay renders it
```

The hard case is cement arriving from the root while the overlay covers it:

```
  root agent cements a row          overlay is covering the viewport
            │                                    │
            └──────────────┬─────────────────────┘
                           ▼
        ReconstructionReason::CoveredAppendWithoutOffset
                  (render.rs:99-108)
                           │
       ┌───────────────────┴───────────────────┐
       │ must NOT evict past a hidden row —    │
       │ append-only scrollback makes that     │
       │ permanent and the row is lost forever │
       └───────────────────────────────────────┘
```

Options considered:

| Option | Trade-off |
| --- | --- |
| **Volatile overlay region (recommended)** | Reuses the palette's viewport-fill and absolute-restore path; scrollable; no alternate screen. Changes renderer invariants, so it needs the full proptest sweep. |
| Expand the inline panel | Cheapest, but cannot scroll and steals root transcript space; does not read as a session. |
| Alternate screen | Blocked by a pinned regression test and an unbuilt planner. |

### Hard cases to specify

1. **Root cement arriving while the overlay is up.** The root agent keeps
   streaming. This is already a named condition —
   `ReconstructionReason::CoveredAppendWithoutOffset`
   (`pluto-tui/src/render.rs:99-108`) — and the overlay must take that path
   rather than evicting past a hidden row, which append-only scrollback makes
   permanent.
2. **Close must restore absolutely**, per `OverlayCloseWithoutOffset`. There is
   no relative tail to rewind over.
3. **`Esc` conflicts.** `Esc` with a live child selected currently cancels that
   child (`state.rs:485-491`). Inside the overlay it must close the view, not
   kill the child. This needs explicit modal precedence; getting it wrong
   destroys work on a keypress a user will reach for reflexively.
4. **Approval precedence.** Root approvals outrank child approvals in the
   shipped design. Specify whether a root approval raised while the overlay is
   open closes it, stacks above it, or defers.
5. **Bounded history.** The overlay cannot show more than the child retained.
   The existing "… older child output omitted …" marker must be visible in the
   overlay, not only in the panel, or the view will read as complete when it is
   not.
6. **Framework boundary.** `pluto-tui/AGENTS.md` requires
   `rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src` to
   produce no matches. The region semantics go in the framework; the Pluto
   child-selection logic stays in `pluto-cli`.

### Entry and exit

Keep `Ctrl+o` for the bounded inline panel — it is cheap and already
documented. Add a distinct binding to open the full view on the selected child,
and make exit explicit. Both bindings must be discoverable from the band row,
which already names its own keys (`state_band.rs:283-310`).

## Phase 5 — Revisit `await` (decision, not code)

Deferred deliberately. `await` currently carries one property nothing else does:
its outcome cannot be lost. It is also the default
(`default_delegate_mode`), so it is what a weak model gets.

Its cost is a steering dead zone. While the parent blocks inside the tool call
the FSM sits in `ExecutingTools`, so no steer boundary occurs
(`runner.rs:4212-4222`) and queued input cannot be delivered. That is not
fixable: a steer is appended as a `Role::User` message
(`runner.rs:4277-4287`), and an assistant message carrying `tool_calls` must be
followed by a result for each, so no user message can be interleaved. The dead
zone is a provider-contract consequence of blocking in a tool call, and any
long `bash` call has it too.

Re-evaluate only after Phase 3 is measured. If push delivery makes `spawn`
reliable, the honest options are to drop `await`, or to relocate the block from
`delegate` to `subagent_result(mode: all)` — one delegate mode plus `detached`,
with the wait in a call whose purpose is waiting. Relocation costs one extra
model request per batch, not per child.

Do not remove `await` before Phase 3 lands. Today it is the only mechanism that
guarantees a child's work reaches the model.

## Phase 6 — Human steering of a live child — **DEFERRED**

> **DEFERRED.** A human steers a child through the root. A root steer is
> applied while the root waits for children, and the root relays it with
> `subagent_send`. That path already records who steered, informs the parent,
> reports rejections to the model, and reuses the composer. It answers
> questions 2, 3, 4 and 6 below without new code.
>
> A direct path SHOULD NOT be built while the root path suffices. It would
> let a human redirect a child behind the parent, which then collects work
> it did not ask for.
>
> Revisit only if Phase 5 keeps `await` blocking without steering. That is
> the one case where the root cannot relay a steer in time. A cheaper
> affordance MAY come first: a key in the child view that closes it and
> prefills the root composer with the child's ordinal.
>
> The analysis below is kept as the design record.

The phases above are all about moving a child's *completed* outcome to the
right place. The strongest missing **interaction** is different: a human cannot
say anything to a running child.

An earlier draft of this section claimed subagents have "no partial progress"
and "no per-child cost." Both were wrong, and the corrections narrow the gap
usefully:

| Claim | Reality | Actual gap |
| --- | --- | --- |
| no live progress | child `TextChunk`, `ReasoningChunk` and tool events already stream into the child transcript (`screen/subagents.rs:247`) | progress pushed to the **parent model**; notices are terminal-only — and discoverability, since the stream needs `Ctrl+o` or the band |
| no per-child cost | per-child token spend is already in the state band and inspector (`state_band.rs:279`) | **monetary** cost, which is not derived anywhere |

The steering gap is the real one, and it is asymmetric in a way worth stating
plainly: **the model can already steer its own children; the human cannot.**

```
   model ──► subagent_send tool ──► SubagentHost::send ──► live child
                                     (tools/subagent.rs:923)
                                            ▲
   human ──► Phase 4 child view ──► (nothing) ─┘
             Esc cancels · Ctrl+o inspects · no input path
```

`subagent_send` is one of the five registered model-facing tools, so the engine
contract is not speculative: `SubagentHost::send(&SubagentId, String) ->
Result<MessageRoute, SubagentError>` exists, and the rejection taxonomy is
already enumerated — `QueueFull`, `PayloadTooLarge`, `DuplicatePending`,
`AdmissionClosed`, `PersistenceFailed` (`tools/subagent.rs:584-592`). Admission
control, queue bounds and persistence are built and exercised.

An earlier draft of this section said the TUI "already handles"
`SubagentEvent::MessageRouted`. It does not — both steering events land in an
**empty discard arm**:

```rust
SubagentEvent::ApprovalWithdrawn { .. }
| SubagentEvent::MessageRouted { .. }
| SubagentEvent::MessageRejected { .. } => {}
```

(`screen/subagents.rs:593-595`). Headless does render every
`MessageRejectionReason` (`runtime/headless.rs:1264-1266`), so the *labels*
exist, but interactive feedback is unimplemented: a steer that was accepted and
a steer that was rejected look identical in the TUI.

The engine side is also not quite finished. `SubagentHost::send` is the
**model-facing** trait; the UI's entry point is `SubagentRuntimeHandle`
(`supervisor.rs:833`), which exposes `cancel_selected`,
`resolve_child_approval`, `withdraw_child_approval`, `status`, `result`,
`restore_transcript` and `shutdown_all` — and **no send**.

What makes it cheap is that the logic underneath is already shared, not that
nothing is missing:

```
   SubagentSupervisor::send_message   ◄── the real implementation
        (supervisor.rs:3354)              validation, admission, queue bounds,
             ▲         ▲                  persistence, rejection taxonomy
             │         │
   SubagentHost::send  │              ◄── model path, two impls (:1387, :2946)
                       │
   SubagentRuntimeHandle::???         ◄── MISSING; 3-line delegation, exactly
        (supervisor.rs:833)               like resolve_child_approval →
                                          route_approval
```

So Phase 6 is three pieces, not one: a **narrow runtime entry point** on
`SubagentRuntimeHandle` delegating to the existing `send_message`, **input
routing** from the child view, and **interactive feedback** replacing the
discard arm. None of them is a new mechanism — and this also means Phase 4 as
currently specified
reproduces the complaint that started this plan. A read-only window onto a child
going wrong gives the user exactly the dead zone that motivated reconsidering
`await`: full visibility, no ability to intervene, cancel as the only verb.

This needs its own scope and acceptance criteria rather than being folded into
Phase 4. At minimum it must settle:

1. **The runtime entry point.** `SubagentRuntimeHandle` needs a send method
   delegating to `send_message`. Keep it narrow: the handle is the UI's whole
   view of the supervisor, and every method on it is reachable from the
   keyboard.
2. **Where input goes.** The overlay is a volatile region with no composer. Does
   steering reuse the root composer with the child as target, or does the
   overlay gain its own input line?
3. **Rejection surfacing.** The discard arm at `screen/subagents.rs:593` must be
   replaced. Five rejection reasons exist and a human needs different wording
   than the model gets — `AdmissionClosed` in particular means "the child is
   finishing" and must not read as an error. An accepted steer also needs
   positive confirmation; today acceptance and rejection are indistinguishable.
4. **Durability and attribution.** A human steer must be distinguishable in the
   child transcript from a model steer, or the child's history silently
   misattributes instruction.
5. **Interaction with deferral.** A steer to a child the root is already waiting
   on (`AwaitingChildren`) extends that wait. Whether that is allowed, and
   whether it re-arms any budget, is a Phase 3 interaction.
6. **Whether the root should know.** A human who redirects a child has changed
   work the parent model is about to collect, with no record in root history.

Do not start this before Phase 4 ships a child view to attach it to.

## Tests and gates

Per-phase, beyond the repo-wide `cargo fmt --check`, workspace Clippy and
`cargo test --locked --workspace`:

| Phase | Additional required gates |
| --- | --- |
| 0 | Registry-level status pagination test that feeds a returned cursor back in. |
| 1 | `pluto-cli` crate gate, reviewed goldens, representative renderer/allocation/instruction workloads, and the heavy `repaint_invariants` pass. The sweep includes `Delegate`, `Steer`, long CJK `SubagentReport` rows, and awaited metrics. Reducer/key tests retain and expand long result/cancel/status text and refresh late identity before batch cement. A real two-process tmux test checks native scrollback, joined identity, unchanged awaited metrics, full expansion, normalized state, no implicit work, and a fresh prompt. Engine tests drive the registered delegate with a blocked root event relay and cover retry/replay plus legacy omission. |
| 2 | Statusline goldens for Transcript, Zen, hidden and empty segments, and concurrent tool activity; representative renderer/allocation/instruction workloads and the heavy repaint sweep. Real supervisor tests cover registration before UI events, enforced capacity, owned/detached retirement, and retained finalization. A controller test checks changed idle ticks and missing-runtime clearing. A real tmux test with Zen and `statusline=[]` checks occupied counts, root versus selected-child cancellation, native scrollback exclusion, normalized idle state, no implicit work, and a fresh prompt. |
| 3 | Real supervisor + SQLite lifecycle tests; registration verified through history insertion **and read-back**, not assignment; deferral tests for a child finishing after the final answer, a child finishing during the check, cancellation during deferral, and budget exhaustion during deferral; a notice written by a previous process delivered by a fresh supervisor. |
| 4 | `PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants`, the `pluto-tui` framework boundary check, and a tmux test — real key routing and overlay restore cross the terminal boundary, which no unit test covers. |

`cargo test -p` is not a substitute for `--workspace`; see the feature
unification section of `AGENTS.md`.

Mutation requirements, per the `AGENTS.md` rule:

- Phase 0: restore the `:` separator and require the new test to fail.
- Phase 1 (classification, done): three mutations, and the first one's result is
  the lesson worth keeping. Making `prompt` the delegate row's name reproduces
  the original defect — but the *first* attempt at that mutation changed
  `call_identity`, and **every test passed**, because the cemented row never
  reaches `call_identity`: it goes through the row builder, and the two had
  become separate definitions of what names a delegate call. The mutation found
  the duplication, not a missing test. `call_target` now delegates to the row
  builder, so there is one definition and the rail and the transcript cannot
  disagree; the same mutation then failed four tests. The other two were drawn
  from the code: dropping `failed` from the result row's total, and counting a
  finished child as `finished` rather than by its terminal status — which is
  the case where three finished rows hide one failure.
- Phase 1 (report bodies, done): restore the empty body and require the `ctrl+o`
  reducer test to fail; drop `failed_rows` from the result total and require the
  same. Both land on the reducer test rather than a row-shape assertion, which
  is the point — a shape assertion passes against an unreachable body, because
  the collapsed row it checks was always correct. One mutation drawn from the
  code: invert the "first non-empty summary line" predicate, which the report
  golden and the reducer test both catch. A row's *expandability* is asserted
  explicitly per case, because a report inside the budget is correctly not
  expandable and a test that demanded expansion everywhere would have to be
  weakened rather than fixed.
- Phase 1 (identity join, done): five mutations. Two reproduce the defects —
  make the row ignore its child index, and drop the re-freeze from
  `restore_subagents`; the first fails four tests, the second only the
  restore-ordering one, which is the test written for it. Three were drawn from
  the code: make the frozen subset keep the whole index rather than the ids its
  row names, drop one of the four `extend` calls in `named_children`, and pass
  an empty `output` when noting a result's children. All three are caught, but
  only one by the golden — the join's correctness lives in what `Screen`
  resolves before the row cements, and a golden built from a hand-supplied
  index asserts the formatting and not the resolution. That is the `f(g())`
  shape the rule names, which is why the joined rows are driven through
  `UiState::reduce`. The `named_children` mutation also showed that a
  cancellation's result repeats ids its arguments already named, so those two
  lines are uniformity rather than coverage; the comment now says so instead of
  claiming otherwise.
- Phase 1 (completion): restore destructive report clipping or first-line-only
  summary selection and require the reducer/key expansion test to lose the tail;
  remove child-event identity refresh and require the held send row to keep its
  fallback. Change the clipping comparison from `>` to `>=` and require the
  exact-column-boundary test to fail. Make awaited completion wait for event
  relay drain and require the registered-tool test with a full root relay to
  time out; swap input/output counters and require its exact 37/11 assertions
  to fail. Remove the bootstrap rejoin and require the second-process native
  scrollback test to lose joined labels. Keep the required tool rows within
  bootstrap's 12-block restored suffix: terminal history capacity is a different
  limit and cannot explain a row excluded before rendering.
- Phase 2: omit pending registrations and require the blocked-registration test
  to fail; omit retained cleanup owners and require the blocked-checkpoint test
  to fail. Remove the inner and outer Zen overrides independently, and drop the
  changed-snapshot redraw join from the controller. Each must fail its relevant
  visibility or idle-tick test. Also mutate a boundary from the rendered count
  or the eighth statusline configuration bit. Make the runtime handoff ignore
  its supervisor snapshot and require the real-terminal test to lose the count.
- Phase 3: drop each of the **seven** eligibility gates independently and require
  a test to fail for each; separately, admit `Await` to eligibility and require a
  test to catch the double-delivered report. The `Idle → AwaitingLlm` redirect
  must be driven through the real runner to a final answer with a child
  outstanding; asserting the FSM predicate is documentation, not a guard. Key
  the deferral guard on durable notice rows instead of live children and require
  a still-running child's cancellation to be caught. Clear the sweep signal
  unconditionally after a query and require a concurrent-completion test to
  catch the lost wakeup. Remove the wakeup on entry into persistence failure and
  require the blocked-checkpoint test to hang rather than pass. Drop the
  reported-failure record and require the two-successive-final-answers test to
  catch the repeated continuation. Clear `notice_id` when reporting a
  persistence failure and require the later-recovery test to catch the lost
  delivery. Discard the delivery outcome again — restore the swallowing `warn!`
  shape at `runner.rs:1872` — and require the blocked-insertion test to catch
  the unbounded re-deferral. Drop the runtime and operation scoping from the
  deferral predicate and require the detached-notice test to catch the extended
  turn. Restore `record.mode == Detached` in the post-commit reread and require
  the extended `lost_commit_acknowledgement_is_confirmed_after_reopen` to catch
  the spurious `Database` error. Make `notice_id` mandatory for `Spawn` on read
  and require the database-upgrade test to catch the unreadable legacy rows.
  Return a `tool_call_id` from `unresolved_calls` for `AwaitingChildren` and
  require the two-process restart test to catch the corrupted message sequence.
- Phase 4: the overlay's scrollback behavior must be mutated, not only its
  predicate — the sweep's "only cement reaches scrollback" property is the one
  that matters, and `pluto-cli/AGENTS.md` records that a property here can pass
  for a reason unrelated to what it claims.
- Every phase: draw at least one mutation from the code written, not from this
  list. This list comes from the same assumptions that will write the tests.

## Open questions

1. ~~Phase 2: may a live-child count override Zen layout and an explicitly hidden
   status segment?~~ **Answered: keep occupied child capacity visible.** The
   override ends when the supervisor releases its last slot.
2. ~~Phase 1: should an `await` delegate row show the child's summary inline
   when cemented, or keep the body behind `ctrl+o`?~~ **Answered: inline,
   bounded by `MAX_TOOL_BODY_LINES`, rest behind `ctrl+o`.** It pays the same
   three lines every other tool body pays, and the outcome of a delegation is
   the most useful thing on the row.
3. ~~Phase 2: count detached children separately in the statusline, or fold them
   into one number with a marker?~~ **Answered: one total/capacity indicator with
   an explicit owned/detached breakdown.**
4. Phase 4: should the overlay follow the selection as `Alt+j` cycles while it
   is open, or pin to the child it was opened on?
5. Phase 4: does the overlay show a finished child's full durable transcript, or
   stay bounded by what the live `ChildView` retained?
