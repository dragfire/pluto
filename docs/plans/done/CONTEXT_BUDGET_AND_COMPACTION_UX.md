# Context Budget Reliability and Long-Task Compaction UX

## Status
**Implementation is complete and validated after the final review fixes.**

- The output reservation, request-sizing snapshot, `/context` report, status
  meter, and immutable compaction lifecycle events are implemented.
- Request-byte and reported-prompt-token instrumentation covers the same
  assembled request, including system, plan, and schema bytes. Until provider
  observations are available, sizing uses the fixed conservative
  3-bytes-per-token prior; adaptive ratio calibration is deferred.
- Foreground summarization writes durable checkpoints from bounded
  model-generated summaries and composes the active checkpoint with newly
  covered history. Coverage boundaries, complete tool-call groups, pinned
  prompts, auxiliary budget accounting, cancellation, silence timeouts, retry
  suppression, and trim fallback are implemented.
- The shipped context status meter shows latest main-request input tokens
  against the full context window. Byte demand and the reservation-adjusted
  budget remain in `/context`; the earlier design below proposed showing demand
  in the meter and is historical.
- `cargo xtask deep` passed (exit 0, 376.0 seconds), including workspace and
  CLI tests, ACP, Clippy, formatting, terminal tests, build targets, and the
  1,024-case repaint sweep. This final run also validates the full-window
  status preference and transient tmux capture harness correction.
- Background compaction remains deferred. No live-provider validation is
  claimed.

The incident diagnosis and source line references below describe the pre-fix
implementation; they are historical and should not be used as current line
locations or current request-size measurements.

Revision 3, after a second review. Changes from revision 2, all of them
corrections:

- **Esc during a summarization must end the turn, not fall back.** Revision 2
  routed user cancellation into the trim fallback, which then issues *another*
  provider request — the opposite of what the key means. User cancellation now
  takes the existing `InterruptionCause::UserCancellation` path and no further
  request is made. Timeout and provider failure keep the fallback. These were
  one outcome in revision 2 and are now three.
- **Compaction must invalidate the read ledger.** A summary deliberately omits
  file contents, but revision 2 never forgot the calls those contents came from,
  so a later `read_file` could answer "unchanged since this session last read
  it" and withhold bytes the model can no longer see. This is the exact hazard
  `runner.rs:2490-2495` documents for elision; compaction reintroduced it.
- **`load_compacted` was under-specified in two ways that break it.** The tail
  query included summary rows (so the active checkpoint appeared twice), and
  pinning could not work at all, because the pinned prompts live in the
  *covered* span the query excludes.
- **Layer 2's justification sentence was inverted a second time.** The
  mechanism (running minimum) was right; the reason given for it named
  observations *above* the estimate as the overflow risk when it is the ones
  *below*. Also: the ladder's floor is now a floor of the ladder, not of
  reality, and a context-length rejection has a defined recovery.
- **A bounded summary can be a truncated summary.** `StopReason::MaxTokens`
  (`providers/mod.rs:195`) is a terminal result, not an error, so revision 2
  would have committed a checkpoint from a cut-off summary and called it
  success. A validity gate now runs before persistence.
- **Pressure is computed from the active request, not durable bytes.** Covered
  rows are retained forever by design, so durable history stays large after a
  successful compaction and would have reported permanent pressure.

Changes from revision 1, all of them corrections:

- **D2's measured ratio was wrong and is withdrawn.** It divided reported
  tokens by the *budget ceiling* rather than by the assembled request, which
  chunked reclamation leaves well below that ceiling. The "~5.1 bytes/token"
  and the "1.7x" it implied were not established. Re-derived below at ~3.7-3.9,
  and even that is an estimate pending instrumentation. D2 is real but roughly a
  quarter the size claimed, and is demoted accordingly.
- **Layer 2's safety asymmetry was stated backwards.** Revision 1 analysed the
  danger correctly and then wrote the evidence rule inverted, and compounded it
  with nearest-rung rounding that systematically over-permits. Rewritten.
- **A fifth defect, D5, was found while checking D2** and is the strongest
  argument in this document for Layer 3. The elision stage's stated premise —
  tool results are 98.7% of conversation bytes — is false on a thinking model,
  where replayed `reasoning` dominates. On the incident session the cheap
  reclaim stage could not reach its target and every trim escalated to dropping
  messages.
- **Layer 3 gained the contracts it was missing**: checkpoint persistence
  (what a summary covers, how checkpoints compose, atomicity, tool-group
  integrity), resource accounting (budget reservation, cancellation, timeout,
  bounded output), and a retry boundary.
- **Layer 4's meter was still dishonest** — numerator and denominator spanned
  different things — and its worked example was simply wrong. Both fixed; the
  denominator now follows from the sizing identity rather than being picked.
- **Layer 4's transcript marker** is split into an immutable event record and a
  live indicator, rather than mutating emitted scrollback.

Written from a reproduced incident: session `166c2b97` on
`openrouter/deepseek/deepseek-v4.1-flash` reported
`elided 29 earlier tool results and dropped 29 messages to fit the 265 KB
request budget` on nearly every turn, while the status line read
`53k/1.05M` — 5% of the window. The user's reading was correct: that session
should never have trimmed at all.

## 1. What is actually wrong

Five separate defects, which a user experiences as one ("compaction fires
constantly and the meter says I have room").

### D1 — The output reservation is taken at face value

`~/.pluto/models.toml:1082`:

```toml
[providers.openrouter."deepseek/deepseek-v4.1-flash"]
max_context_size = 1048576
max_output_size  = 943718      # 90% of the window
```

`ResolvedHistoryBudget::automatic_bytes` (`pluto-engine/src/context.rs:44`)
subtracts `max_output_size` wholesale. Its only guard is `tokens < window`;
943,718 < 1,048,576 passes:

```
  1_048_576  window
-   943_718  output reservation          <- D1
-     8_192  safety (window/100 clamped 1_024..8_192)
-     6_000  overhead (system + schemas, ~18 KB / BYTES_PER_TOKEN)
= ~  90_666  tokens  x 3 bytes = 271_998 B = 265 KB
```

That reproduces the incident's notice exactly; `~18 KB` of system prompt plus
tool schemas is the only free variable and it lands on 265 KB.

The reservation is not merely large, it is unused: `grep -rn 'max_tokens'
pluto-engine/src/providers/` returns nothing. **The engine never sends a
`max_tokens`.** It is holding back 943k tokens for an output it does not bound
and that in practice runs a few thousand tokens.

The existing `>= window` branch is the degenerate case of a problem that starts
far earlier. A declared output at 90% of the window is a catalog repeating the
model's headline completion capability, not describing an input/output split.

This is the whole of the reported symptom. D2-D5 are why the subsystem will
misbehave again on a different model.

### D2 — The bytes/token ratio is an unvalidated constant

`BYTES_PER_TOKEN = 3` (`pluto-engine/src/context.rs:183`). It has never been
checked against a real request, and the engine has had the means to check it all
along: `ChunkUsage.prompt_tokens` is parsed
(`providers/openai_types.rs:57`), carried on `StreamEvent::Done` with its cache
breakdown, and lands in `TokenMeter::record_usage`
(`pluto-cli/src/ui/screen/token_meter.rs:47`). Every request yields an exact
`(bytes_sent, prompt_tokens)` pair. Nothing feeds it back into sizing.

**Revision 1's measurement was invalid** and the correction matters, because it
changes this defect's priority. It computed `265 KB / 53k tokens = 5.1`, but
265 KB is the *budget*, not the request. `trim_history` reclaims toward
`(total - budget).div_ceil(budget / 2) * (budget / 2)`
(`context.rs:371-372`), which on this session is:

```
total 585_086  budget 271_998  chunk 135_999
target = ceil(313_088 / 135_999) * 135_999 = 3 * 135_999 = 407_997
```

A 407,997-byte target against a 585,086-byte history leaves roughly 177 KB of
history, plus the inserted system message. So the assembled request was on the
order of **~195-205 KB, not 265 KB**, and the implied ratio is **~3.7-3.9**.

The direction of D2 survives — 3 is too low, so the byte budget under-fills the
window — but the magnitude drops from ~1.7x to ~1.25x. The pairing is loose
anyway: the 53k reading and the 585 KB snapshot are from different moments.

**Nothing here is established, and the plan must stop asserting that it is.**
The ratio is to be *measured*, by instrumenting the assembled request with the
same `message_bytes` estimator used for sizing — system message and appended
plan included — and logging it against the provider's `prompt_tokens` for that
same request. Until that instrumentation lands, no number in this section is a
design input.

Live tokenization stays rejected: it needs each model's vocabulary and the
OpenRouter catalog is hundreds of models deep. Calibration from reported usage
gets the answer for free.

### D3 — There is no compaction, only loss

`trim_history` (`pluto-engine/src/context.rs:346`) has exactly two reclaim
stages:

1. `elide_oldest_tool_results` — replace a tool result's content with
   `[N bytes of <tool> output elided to fit the request budget. Re-run the call
   if you still need it.]`, and `forget_call` its id so the tools layer stops
   answering for it.
2. drop whole messages off the front.

Both destroy information and put nothing in its place. The stub is an
instruction to redo work. `context.rs:337` says so deliberately:
*"Summarization is excluded: it costs a model call and can invent detail."*

For a long-running task this is a treadmill. `RETAINED_TOOL_RESULTS = 10`
bounded by `budget / RETAINED_TOOL_RESULT_BUDGET_SHARE` means the newest few
reads are safe; the model hits a stub, re-reads the file, that read becomes the
newest, and something else is elided to pay for it. The incident transcript is
this loop verbatim — re-reading `supermario.html`, mis-locating a class, hunting
line offsets that had been established and then stubbed.

`CompactionMode` (`pluto-engine/src/config.rs:116`) is `Auto | Off`, where
`Auto` means "apply the window-derived byte budget" and `Off` means "don't".
Neither value summarizes anything. The feature the user is asking about does
not exist; what exists is a trimmer wearing its name.

### D4 — The meter measures something the trimmer does not use

`pluto-cli/src/ui/components/status.rs:199` renders
`TokenMeter::context_tokens()` (last request's `prompt_tokens`) over
`context_limit()` (the full catalog window). The trimmer works in bytes against
a slice of that window. The two never look at the same number, so `53k/1.05M`
read as 5% used while the trimmer was over budget.

Worse than a wrong denominator: the numerator is the *post-trim* request. The
meter reports how full the window is after the pressure has been relieved, so
the pressure itself is never visible. A user watching that number cannot see a
compaction coming and cannot see that one happened.

Secondary: the notice re-fires every turn, because it is gated on
`prepared.touched() > trim_reported` (`runner.rs:2501`) and `touched` grows by
one with each appended tool result.

### D5 — Elision's premise does not hold on a thinking model

`elide_oldest_tool_results` documents its trade at `context.rs:275-279`:

> Tool results are 98.7% of conversation bytes in practice (measured across a
> 5.8 MB session database) ... Assistant reasoning is the irreplaceable part and
> is 1.2% of the bytes. Eliding the former to preserve the latter is the whole
> trade.

On the incident session that distribution is inverted. Measured directly:

| field | bytes | share |
|---|---|---|
| assistant `reasoning` | 313,227 | 53.5% |
| `tool_calls_json` (arguments, replayed every request) | 160,820 | 27.5% |
| **tool result `content` — the only elidable bytes** | **103,883** | **17.8%** |
| assistant + user `content` | 3,476 | 0.6% |
| framing (115 x 32) | 3,680 | 0.6% |
| total | 585,086 | |

`message_bytes` (`context.rs:189`) counts `reasoning` deliberately and
correctly — a thinking model replays it on every request. But that makes
elision structurally unable to do its job here: it can touch 17.8% of the
bytes, and `retention_cutoff` protects the newest ten of those. Against a
407,997-byte target it can reclaim perhaps 85 KB, a fifth of what is needed. So
stage 2 always runs, and stage 2 drops messages — which on this session means
dropping *the reasoning*, the part the comment calls irreplaceable.

The 98.7% figure is not wrong, it is unrepresentative: measured before thinking
models, across sessions whose bytes were tool output. The model in this incident
carries `reasoning_style = "nested"` and 53.5% reasoning.

Two consequences:

- The cheap stage cannot be relied on, so a trim is far more destructive in
  practice than the design intends. This is the strongest case for Layer 3:
  summarization is the only stage that can reclaim *reasoning* bytes without
  discarding what they established.
- The comment must be corrected in the same change, with the distribution
  stated as workload-dependent. Leaving it is a doc asserting something the
  data contradicts.

## 2. Design

Per `AGENTS.md` design-before-code, stated up front: the **boundary** is a
single `ContextSizer` that owns every tokens/bytes conversion and is the only
reader of the ratio prior; the **extension point** is a `Compactor` trait
selected by a closed enum classified once from config; the **failure modes** are
that an uncalibratable model keeps the prior, a skipped or failed compaction
falls back to today's elide/drop with a warning and a user-visible notice and an
explicit retry boundary, and a compaction that cannot be afforded within the
prompt-turn budget is not attempted at all.

### Layer 0 — One authority for request size

Today three independent notions of "how big is the request" coexist and never
reconcile:

| site | unit | source |
|---|---|---|
| `message_bytes` sum in `trim_history` | bytes | measured |
| `automatic_bytes` | tokens -> bytes | catalog + `BYTES_PER_TOKEN` |
| `TokenMeter::context_tokens` | tokens | provider truth |

One owner, in `pluto-engine/src/context.rs`:

```rust
pub struct ContextSizer {
    window_tokens: u32,
    output_reserve_tokens: u32,
    safety_tokens: u32,
    ratio: BytesPerToken,
}

impl ContextSizer {
    /// The single sizing snapshot. Every number the UI shows and every number
    /// the trimmer uses comes from one of these, so they cannot disagree.
    pub fn snapshot(&self, system_bytes: usize, schema_bytes: usize)
        -> ContextSnapshot;
    /// Fold one completed request's ground truth back into the ratio.
    pub fn observe(&mut self, request_bytes: usize, prompt_tokens: u64);
}
```

`ContextSnapshot` is a plain DTO (public fields) carrying `window_tokens`,
`output_reserve_tokens`, `advertised_output_tokens` (so the UI can say the
clamp fired), `safety_tokens`, `overhead_tokens`, `history_budget_bytes`,
`ratio`, `observations`, and `compaction_threshold_bytes`. The CLI renders it
without the engine knowing what a status line is — `AGENTS.md`'s "a module that
*decides* something must not import the words from the module that only renders
them."

`BYTES_PER_TOKEN` stops being `pub` and becomes `BytesPerToken::PRIOR`, private
to the module. `ResolvedHistoryBudget::Automatic` keeps its shape as the
*configuration* of a sizer; `automatic_bytes` becomes a thin call into it so the
existing tests at `context.rs:1091-1165` keep their subject.

The snapshot satisfies one identity, which is what makes Layer 4 honest:

```
history_budget_bytes / ratio
    == window_tokens - output_reserve_tokens - safety_tokens - overhead_tokens
```

### Layer 1 — Clamp the output reservation (fixes D1)

Replace the `match max_output_tokens` in `automatic_bytes` with one clamp:

```rust
const OUTPUT_RESERVE_SHARE: u32 = 4;        // at most a quarter of the window
const OUTPUT_RESERVE_CEILING: u32 = 65_536; // absolute cap, in tokens

let share = window / OUTPUT_RESERVE_SHARE;
let reserve = max_output_tokens
    .unwrap_or(OUTPUT_RESERVE_CEILING)
    .min(share)
    .min(OUTPUT_RESERVE_CEILING);
```

Properties:

- The special-cased `>= window` branch and the `default_output()` fallback
  collapse into the same expression. One clamp, not a guard plus a fallback —
  the two could previously disagree.
- `z-ai/glm-5.2:free` (256000/256000, the case the existing comment cites) and
  `deepseek-v4.1-flash` (1048576/943718, this incident) are now the same case,
  which they always were.
- `tracing::warn!` still fires when the advertised value is discarded, naming
  both numbers, so a catalog bug stays diagnosable. The snapshot carries the
  advertised value so `/context` can say it too.
- A model that advertises a *modest* output keeps it: 8k advertised on a 200k
  window stays 8k.

Verification on the incident: `min(943_718, 262_144, 65_536) = 65_536`, so
`(1_048_576 - 65_536 - 8_192 - 6_000) x 3 = 2_906_544 B = 2838 KB`. The
session's entire 585 KB history fits with room to spare and never trims.

**Resolved from review:** this clamp lands independently and first. Whether to
start *sending* `max_tokens`, which would make the reservation mean something,
is a provider-contract change for every endpoint and is explicitly out of scope
here. The one exception is the summarization request in Layer 3, which bounds
its own output because that prompt is the engine's, not the user's.

### Layer 2 — Calibrate the ratio from reported usage (fixes D2)

Two independent constraints, and revision 1 got the first one backwards.

**Constraint 1: the error must be conservative, and conservative means *low*.**

The budget is `available_tokens x ratio` bytes. If the assumed ratio exceeds the
true one, the request carries more tokens than the window has room for, and the
provider rejects it — a hard turn failure. If the assumed ratio is below the
true one, the request under-fills the window: a visible, recoverable trim.
Therefore **over-estimating the ratio is the dangerous direction**, and every
rule must resist moving up and welcome moving down:

- **Round down, never to nearest.** An observation of 3.8 selects the 3.5 rung,
  not 4.0. Nearest-rung rounding permits ~5.3% more input than observed, which
  is error in the one direction that fails hard.
- **Upward steps need more evidence than downward.** A step to a denser-bytes
  rung (larger ratio, larger budget) requires `UP_OBSERVATIONS` consecutive
  supporting observations (proposed: 5). A step down requires
  `DOWN_OBSERVATIONS` (proposed: 2), and a single observation whose ratio falls
  **below the current rung** corrects immediately, without waiting for a
  consecutive run. Denser-than-assumed tokenization is the overflow case; it is
  not something to confirm at leisure.
- The estimator tracks a **conservative low-water ratio, not a mean.** An EMA of
  the mean is the wrong statistic: half the observations lie *below* it, and a
  true ratio below the assumed one is the overflow case — `assumed > true`
  means the byte budget maps to more tokens than the window holds. (Revision 2
  specified the right mechanism and gave the inverted reason; the reason is
  corrected here, the mechanism is unchanged.) Track a low quantile of a
  bounded observation window (proposed: the minimum of the last 16), with slow
  upward decay so a single dense request does not pin the ratio down forever.
- **The ladder's floor is a floor of the ladder, not of reality.** Content can
  genuinely tokenize below 3 bytes/token — base64 payloads and minified
  bundles do. So the ladder extends downward, `[2.0, 2.5, 3.0, 3.5, 4.0, 4.5,
  5.0, 6.0, 8.0]`, with 3.0 remaining the *prior* rather than the minimum.
  Observations below the lowest rung clamp to it and raise a
  `tracing::warn!` naming the observed value: at that point the budget is
  knowingly optimistic and `MIN_AUTOMATIC_HISTORY_BYTES` is the only remaining
  guard. A floor is unavoidable — the ratio divides — so the honest design is a
  low one that says when it has been hit.

**Constraint 2: the budget must be stable across turns, or prompt caching dies.**

`trim_history` reclaims in chunks of `budget / 2` specifically so the retained
prefix holds still and the provider's cache keeps hitting
(`context.rs:360-373`, guarded by
`the_window_start_holds_still_while_messages_are_appended` at
`context.rs:762`). A budget that moves every turn moves the trim boundary every
turn and destroys exactly what that chunking buys. This is why the ratio is
quantized to a coarse ladder — `[3.0, 3.5, 4.0, 4.5, 5.0, 6.0, 8.0]` — rather
than tracked as a float: within a rung the budget is bit-identical across turns.

**The ratio is a property of content, not only of the tokenizer.** Review is
right, and it has a design consequence rather than just a caveat: the same model
reading minified JavaScript and reading prose has materially different ratios,
so a ratio learned early in a session can be invalidated by a change of
workload mid-session. That is precisely why the estimator is a *running low*
over a bounded recent window with immediate downward correction, not a
converging average over the session. Observations are keyed by model id and
reset on a model switch — a different tokenizer invalidates the history
outright — but within a model the estimator never stops tracking.

Threading required: `observe` needs `request_bytes` measured over the *same*
span the provider counted, with the *same* estimator used for sizing — system
message and appended plan included, not just history. `PreparedContext`
(`context.rs:130`) grows a `request_bytes` field computed as
`messages.iter().map(message_bytes).sum()` after assembly; the runner carries it
to where `StreamEvent::Done` usage is handled (`runner.rs:2666`). Tool schemas
are not in `messages` and must be added from the same `serde_json` sizing the
budget already does, or numerator and denominator span different things again.

Notes:

- `cached_input_tokens` is a *subset* of `prompt_tokens`
  (`providers/openai_types.rs:76-78`), so a cache hit does not skew the ratio.
  No special handling.
- A provider that reports no usage leaves the ratio at the prior.
  `BudgetWarning::TokenUsageUnavailable` (`agent/budget.rs:174`) already exists
  for this and is reused, not duplicated.

**What calibration does not protect against, stated narrowly.** Every rule
above is driven by `prompt_tokens` from a *completed* request. A request that
overflows is rejected before any usage arrives, so the learned ratio cannot have
been corrected by the event that needed correcting. Calibration therefore
protects against **gradual** drift — content growing denser over turns, caught
by the next observation — and not against a single first request that overflows
on first contact. The protections for that case are the conservative floor, the
`safety` reservation, and the clamp in Layer 1; not the calibrator. Revision 2's
"welcomes moving down" phrasing implied otherwise.

**Bounded recovery from a context-length rejection.** There is no typed variant
for this today: such a rejection arrives as `ProviderError::Http` or the parsed
rejection variant (`providers/mod.rs:89-102`). Classifying it belongs in the
adapter, where wire details already live, not in the runner —
`ProviderError::ContextLengthExceeded` added in `openai.rs` from the provider's
own error code where it supplies one. Behavior on a classified rejection: step
the ratio down one rung immediately, reassemble, and retry **once**. A second
rejection surfaces as an error rather than a loop. An *unclassified* rejection
stays a generic failure and moves nothing — guessing at a provider's prose is
how a retry loop gets built on a message that meant something else. OpenRouter
proxies many upstreams and will not always supply a usable code; that is a known
limit of this recovery, not an oversight.
- In-memory only. Persisting per-model ratios would make turn one of a new
  session calibrated, but a long-running task has many turns; the sqlite
  migration is not worth it yet. A decision, not an oversight.

### Layer 3 — Summarizing compaction (fixes D3, and D5's escalation)

A new stage *ahead of* elide and drop, not a replacement. D5 is why it is not
optional: on a thinking model the cheap stage cannot reach its target, so
without summarization every trim escalates to dropping reasoning.

The existing refusal at `context.rs:337` names two real costs. Both are
answered rather than ignored:

- *"costs a model call"* — one call per compaction event, bounded and accounted
  for (below). The alternative being paid today is a re-read loop plus dropped
  reasoning.
- *"can invent detail"* — the comparison is not summary-vs-truth. A summary
  replaces spans that are **already gone** under the current design, where the
  model is told `N bytes were here, re-run the call`. Further: the durable
  history in SQLite is never rewritten, and the summarization prompt records
  decisions, constraints, and paths touched while omitting anything
  re-derivable — file contents are re-readable, the reasoning about them is not.

#### 3a. Checkpoint persistence contract

Revision 1 said `entry_kind = 'summary'` and stopped, which identified an entry
without identifying what it replaces. `load_entries` flattens every row through
`HistoryEntry::into_message` (`store/mod.rs:266`) and discards row ids, so there
is nothing for a boundary to refer to. The contract:

- **Covered-through id.** A migration adds `covers_through_id INTEGER NULL` to
  `messages`, meaningful only for `entry_kind = 'summary'`. It holds the
  `id` of the newest row the summary consumed. (Revision 1's claim that no
  migration was needed was wrong.)
- **Checkpoint selection, deterministically.** A new
  `load_compacted(session_id)` returns the active checkpoint, the pinned
  prompts, and the live tail. The checkpoint is
  `WHERE entry_kind = 'summary' ORDER BY covers_through_id DESC, id DESC
  LIMIT 1` — the `id` tiebreak is load-bearing, because a retried compaction
  can produce two summaries at the same boundary and `covers_through_id` alone
  does not order them.
- **The tail excludes summaries.** Revision 2 said "every row with
  `id > covers_through_id`", which includes summary rows: with messages 1-100
  and a summary at id 101 covering through 60, summary 101 is both the
  checkpoint and a member of its own tail. Review reproduced this in SQLite.
  The tail is `WHERE id > :covers_through AND entry_kind != 'summary'`.
  Superseded summaries are excluded by the same predicate, which is what keeps
  the chain from accumulating in the request.
- **Pinned prompts come from the covered span, so the query must return
  them.** `pinned_prompts` operates on history it can see, and the prompts it
  pins — the opening task above all — are below the boundary by construction,
  in the span the tail excludes. Revision 2's "reuse `pinned_prompts`" was
  therefore unimplementable as written. `load_compacted` returns them
  explicitly: the lowest-id `role = 'user'` row, and the highest-id one,
  deduplicated against each other and against the tail so a recent instruction
  already in the tail is not sent twice. The assembled order is
  `[system][pinned][summary][tail][plan]`.
- `load_entries` keeps its signature and its callers; the compacted view is a
  separate read so auditing and replay still see everything.
- **Composition.** Summaries form a chain, and **only the newest is ever
  sent**. A later compaction's input is `[active summary][rows after it]`, and
  its own `covers_through_id` is the newest row it consumed. Older summaries are
  superseded, never concatenated — concatenating is how a summary chain grows
  without bound and re-creates the problem.
- **Atomicity.** The write is a single `INSERT` and deletes nothing, so there is
  no torn state to reason about: a crash before commit leaves the previous
  checkpoint active, a crash after leaves the new one active, and no interleaving
  produces a third outcome. This is the reason not to delete covered rows, over
  and above auditability.
- **Boundary integrity.** `covers_through_id` may not fall inside a tool-call
  group: every `tool_calls` issued at or before the boundary must have its
  matching tool-result row at or before it too, or the request opens with an
  orphaned call. Candidate boundaries are filtered to ids satisfying that, which
  is the persistent analogue of the existing
  `while start > 0 && history[start].role == Role::Tool` rewind
  (`context.rs:404-405`).
- **Pinning.** The opening task and the newest user instruction are always
  present regardless of the boundary. `pinned_prompts` (`context.rs:416`)
  remains the single definition of *which* rows those are; `load_compacted`
  supplies the rows it needs to choose from, rather than a second notion of what
  is pinned living in SQL.
- **Tool visibility must be invalidated.** A summary omits file contents on
  purpose, which means the calls that produced them are no longer answerable
  from the request — exactly the condition `runner.rs:2490-2495` already
  describes for elision: *"a stub says re-run the call and the re-run answers
  from state the model can no longer see."* Without invalidation, `read_file`
  can reply `"<path> is unchanged since this session last read it"`
  (`tools/fs/read.rs:173`) and withhold bytes compaction removed, and
  `edit_file` can accept a path whose revision evidence the model can no longer
  see. So publishing a checkpoint returns the structured
  `tool_call_id`s it subsumed — the same `Vec<String>` shape as
  `TrimOutcome::elided_tool_calls` — and the runner applies
  `ExecutionContext::forget_call` to each, through the existing loop rather than
  a parallel one. The artifact ledger does the rest
  (`tools/context.rs:651-658`).

#### 3b. Resource contract

A provider call inside context assembly is a request the existing accounting
cannot see. Review is right that this is a hole, not a detail.

- **Reservation.** The compaction request is reserved against the active
  `PromptTurnBudgetTracker` *before* it is issued, incrementing
  `BudgetKind::ModelRequests`, `ActiveTime`, and `TotalTokens`. If the
  reservation would exhaust any dimension, **compaction is not attempted** — it
  falls to trim with a notice. A turn must not be killed by the mechanism meant
  to keep it alive.
- **Excluded from `NoProgress`.** A summarization is not a futile model request,
  and counting it would accelerate a futility stop
  (`BudgetKind::NoProgress`, `agent/budget.rs:78-85`) caused by the very
  mechanism trying to prevent one. This exclusion is deliberate and must be
  written down next to the counter, or the next reader will read it as a missed
  call site.
- **Three outcomes, not one fallback.** Revision 2 collapsed cancellation,
  timeout, and failure into "falls to trim", which is wrong for the first:
  falling back issues *another* provider request, so pressing Esc would be
  answered by more model work. Corrected:

  | outcome | behavior |
  |---|---|
  | user cancellation | end the turn via `finalize_interrupted_prompt_turn` with `InterruptionCause::UserCancellation` (`store/mod.rs:149`). **No subsequent provider request.** |
  | timeout | trim fallback, retry boundary advances |
  | provider failure | trim fallback, retry boundary advances |
  | unaffordable (reservation would exhaust a dimension) | trim fallback, no attempt made, retry boundary advances |

  Cancellation is the only one that is not a fallback, because it is the only
  one where the user has said to stop.
- **Cancellation plumbing.** The summarization shares the turn's existing
  `CancellationToken` (`runner.rs:2436`), so Esc reaches it the same way it
  reaches a stream, and the cancellation is observed at the same `biased`
  `tokio::select!` discipline the stream loop uses.
- **Timeout.** `model_silence_timeout`, the same value the main stream uses
  (`runner.rs:2437`). No new knob.
- **Bounded output.** The summarization request sends `max_tokens`
  (proposed: 2,048). This is the narrow, safe form of the deferred open
  question: the prompt is the engine's own, the reservation is real, and an
  unbounded summary defeats the purpose.
- **Summary reasoning effort.** A reasoning-capable provider uses the lowest
  effort its model explicitly supports. If the provider supports selectable
  reasoning but has no supported-effort metadata, it warns and uses `Low`;
  providers without reasoning support, including custom providers that do not
  override the default, omit the reasoning parameter.
- **A validity gate runs before persistence.** A bound on output is a bound on
  usefulness too, and `StopReason::MaxTokens` (`providers/mod.rs:195`) is a
  *terminal* variant alongside `EndTurn` — not an error — so a truncated summary
  arrives looking exactly like a complete one. A checkpoint is committed only
  if the summary: stopped with `EndTurn` (a `MaxTokens` stop is rejected
  outright), is non-empty after trimming whitespace, and meets a minimum length.
  A rejected summary is a *failed* compaction for retry purposes and nothing is
  written. Reclaimed bytes cannot stand in for this check — a truncated summary
  can reclaim the most of all, by saying the least.
- **Usage routing.** Summary usage adds to `BudgetUsage.reported_input_tokens`
  and `reported_output_tokens` — it is spend and must be visible as spend — but
  must **not** overwrite `TokenMeter::context_tokens`, which means "how full is
  the window" and would be corrupted by a short summarization request landing
  after a large one. `AgentEvent::StreamUsage` currently feeds both, so the
  event needs to say which request it describes.

#### 3c. Trigger and retry boundary

- Trigger at a **soft threshold** — proposed 70% of budget — so compaction
  happens with headroom rather than in a panic. Overflow still falls through to
  elide, then drop, unchanged.
- **Effectiveness target.** A compaction that passes the validity gate must
  also reclaim at least `MIN_RECLAIM_SHARE` of the budget (proposed: 25%) to
  count as effective. A valid but ineffective summary is committed anyway — the
  work is not wasted — and it is not a provider or validation failure. It resets
  the consecutive true-failure streak and uses the base growth gap before the
  next attempt. The two checks are ordered and not interchangeable: validity is
  about whether the summary says anything, effectiveness about whether saying
  it helped.
- **Retry boundary.** Review is right that revision 1 would retry every
  request: failure at 70% falls back to trimming, trimming does nothing below
  100%, and the next assembly is still above 70%. A provider or validation
  failure and a valid-but-ineffective checkpoint each record the history
  high-water mark they were attempted at; the next attempt waits until durable
  history grows by a **growth gap** beyond that mark. Provider and validation
  failures advance the consecutive failure
  count; the gap starts at `budget / 8` and doubles per consecutive failure,
  capped at `budget / 2`. A valid but ineffective checkpoint commits, resets
  that failure count, and suppresses another attempt by the base gap. A deferred
  attempt that never issued a model request, such as when no safe boundary
  exists, does not spend a failure strike. After
  `MAX_CONSECUTIVE_FAILURES` (3) consecutive provider or validation failures,
  summarization is disabled for the session with a single warning and the
  session runs in `Trim` mode. A successful effective checkpoint resets gap
  and counter.
- **Mode.** `CompactionMode` grows a third variant so three behaviors stop being
  two: `Summarize` (new default), `Trim` (today's `Auto`), `Off`. Matched
  exhaustively; `Auto` stays accepted as a config alias for `Trim` so existing
  `config.toml` files keep working.

#### 3d. Prompt-cache effect

A checkpointed summary is byte-identical across every turn until the next
compaction, whereas a chunked drop boundary advances every `budget / 2` bytes
and costs a full prefill each time. Summarization is therefore *better* for the
cache than the current design, not a compromise with it — worth stating,
because `context.rs:337` reads as though cache stability argued against it.

**Resolved from review:** foreground only, under the cancellation and timeout
controls above. Background checkpoint publication adds coordination on top of a
checkpoint contract that does not exist yet; it can be considered once 3a has
shipped and proven.

### Layer 4 — Make the instruments honest (fixes D4)

**Both values come from one `ContextSnapshot`.** Revision 1 changed only the
denominator, which left a numerator that includes system and schema tokens over
a denominator that excludes them. From the Layer 0 identity, the span that
contains the numerator is `window - reserve - safety`:

```
numerator   = prompt_tokens of the last request   (system + schemas + history)
denominator = window_tokens - output_reserve_tokens - safety_tokens
            = history_budget_bytes / ratio + overhead_tokens
```

On the incident, post-Layer 1: `1_048_576 - 65_536 - 8_192 = 974_848`, so the
meter reads `53k/975k`. Revision 1's `310k` was wrong with no derivation;
review's `969k` is the budget alone, which is the right figure for the budget
and the wrong one for a numerator that carries overhead. Adding overhead back
gives 975k, and the identity is what guarantees the two framings reconcile
instead of being reconciled by hand.

**Pressure must be visible before relief, and must not be archive size.** The
numerator is post-trim, so on its own it hides the pressure that caused the
trim. But revision 2's proposed pressure signal — durable history bytes — is
wrong once Layer 3 exists: covered rows are retained forever by design (that is
what makes the checkpoint write atomic), so after a *successful* compaction the
durable total stays large while the request has ample room. It would report
permanent pressure and never fall.

Pressure is the demand on the **active** request, measured before fallback
trimming:

```
pressure_bytes = checkpoint + pinned prompts + live tail + overhead
```

That is what the budget is compared against, so it is what the indicator shows,
and it drops the moment a compaction succeeds. Archive size — total durable
bytes, and what the checkpoint covers — is real and worth seeing, but it is a
separate figure shown in `/context` as history retained, never as occupancy.

**A `/context` command** printing the whole snapshot: window, output reserve and
whether the advertised value was clamped, system bytes, schema bytes, live
history bytes, durable history bytes, budget, calibrated ratio with observation
count, compaction threshold, and the active checkpoint with what it covers. This
is the one-line answer to the question that prompted this plan and currently
requires reading `context.rs`.

**Immutable record, live indicator.** Review is right that a mutable transcript
marker fights the renderer, which emits a line once and never revises it.
Split:

- A **compaction event record** is appended to the transcript once, immutable,
  stating what happened and when — one line per event, which is also the
  scrollback a user scrolls back to.
- The **changing count** lives in the live indicator (the status band), which is
  already repainted and already the home for mutable state.

That boundary replaces the `AgentEvent::Progress` line re-emitted whenever
`touched()` grows (`runner.rs:2501`), and the transition is validated by
`pluto-cli/AGENTS.md`'s `repaint_invariants` sweep and the tmux real-terminal
gate — per `AGENTS.md`, a scrollback-emission change is exactly the class of bug
that is invisible to unit tests and only observable at a terminal.

## 3. Sequencing

| phase | contents | ships alone? |
|---|---|---|
| 1 | Layer 1 clamp, `ContextSizer` + `ContextSnapshot`, `/context`, D5 comment correction | Yes — fixes the reported symptom |
| 2 | Layer 4 meter from the snapshot, pressure indicator, immutable event record | Yes |
| 3 | Layer 2 instrumentation (measure the real ratio and publish it), then calibration | Instrumentation first, calibration only on the data |
| 4 | Layer 3a checkpoint contract + migration | Yes, inert until 4b |
| 5 | Layer 3b/3c compactor, resource contract, retry boundary, `CompactionMode::Summarize` | Yes |

Phase 1 is deliberately small and independently landable: the incident is a
one-expression bug, and a user hitting it today should not wait on a
summarization subsystem. Phase 3 is split because, per D2, there is currently no
validated measurement to calibrate against — shipping a calibrator before the
instrumentation would be tuning against an estimate.

An immediate per-user workaround exists and belongs in the phase 1 release note
— `max_output_size` is the only reachable lever, since `max_history_bytes` is
`None` in the catalog (`agent/catalog.rs:383`) and is not exposed in
`config.toml`:

```toml
# ~/.pluto/models.toml
[providers.openrouter."deepseek/deepseek-v4.1-flash"]
max_output_size = 65536   # was 943718
```

## 4. Verification

Per `AGENTS.md` "Tests written for a specific bug" — every test below must be
shown to fail against the reintroduced defect before it counts.

**D1.** `automatic_bytes(1_048_576, Some(943_718), 18_000, 0)` must yield a
budget above a stated share of the window. Reintroduce the face-value
subtraction and confirm the test reports it. The existing cases at
`context.rs:1091-1165` must be re-derived against the new clamp rather than
patched to match it — several encode `default_output()` behavior the clamp
subsumes.

**D2.** Two distinct gates, because the defect has a measurement half and a
policy half:

- *Instrumentation*: assemble a request, assert `PreparedContext::request_bytes`
  equals `messages.iter().map(message_bytes).sum()` plus schema bytes — that is,
  that the observed span is the sized span. This is the test revision 1's
  invalid measurement would have failed.
- *Policy*: feed `ContextSizer::observe` a sequence and assert the conservative
  rules hold — an observation of 3.8 selects 3.5 and not 4.0; an upward step
  takes `UP_OBSERVATIONS` and does not occur at `UP_OBSERVATIONS - 1`; a single
  below-rung observation corrects downward immediately. The asymmetry is the
  defect revision 1 shipped in prose, so a test that only checks convergence
  would have passed against it.
- *Stability*: the budget is unchanged across appends that do not cross a rung.
- *Floor*: an observation below the lowest rung clamps and warns rather than
  producing a sub-floor ratio or a degenerate budget.
- *Rejection recovery*: a classified context-length rejection steps the ratio
  down and retries exactly once; a second rejection surfaces as an error. An
  unclassified rejection moves the ratio by nothing.

**D4 — one snapshot.** Assert the Layer 0 identity holds for the rendered pair:
`denominator == history_budget_bytes / ratio + overhead_tokens`. This is the
property that made revision 1's `310k` and revision 2's span mismatch possible,
and it is checkable rather than reviewable.

**D4 — pressure falls on success.** After a successful compaction the pressure
figure must drop, while the archive figure does not. Revision 2's durable-bytes
signal fails this and would have reported permanent pressure.

**Prompt-cache invariant.** `the_window_start_holds_still_while_messages_are_appended`
(`context.rs:762`) must pass unmodified. If a change requires editing that test,
the change is wrong.

**D3/3a — restart reconstruction.** Compact a session, assert the assembled
request, then **drop the store and reopen it from disk** and assert a
byte-identical assembly — including that the pinned opening task is still
present, since it lives in the covered span and is the thing revision 2's
`load_compacted` could not have returned. This is the gate for the row-id
hazard: the current loader discards ids, and an in-process test that keeps the
`Vec` around would pass against a checkpoint that cannot be reconstructed. Per
`AGENTS.md`, a bug that only crosses a restart needs a test that crosses a
restart.

**D3/3a — no summary appears in its own tail.** Compact twice, so the session
holds two summaries, and assert the assembled request contains exactly one. The
naive `id > covers_through_id` predicate puts the active checkpoint in the tail
and the superseded one beside it; review reproduced that in SQLite, so this test
has a known-failing implementation to be checked against.

**D3/3a — deterministic selection.** Two summaries with the same
`covers_through_id` (the retry case) must select the same one on every load.
Without the `id DESC` tiebreak this is whatever SQLite returns.

**D3/3a — boundary integrity.** A checkpoint boundary may never be selected
inside a tool-call group; property-test over histories with interleaved calls
and results that the assembled request never opens with an orphaned tool result.

**D3/3a — visibility invalidation, through the runner.** Read a file, compact so
the read is subsumed, then read it again **via the runner**, and assert the
contents come back rather than `"unchanged since this session last read it"`.
Per `AGENTS.md`'s rule against `f(g())`, this must drive the real call path and
assert what the tool emitted; asserting that `forget_call` empties the ledger
proves only that `forget_call` works, which was never in question.

**D3/3b — resource contract.** A compaction that would exhaust any budget
dimension is *not attempted*; summary usage appears in `BudgetUsage` spend and
does **not** move `TokenMeter::context_tokens`; `NoProgress` does not advance.

**D3/3b — cancellation ends the turn.** Cancel during a summarization and assert
the turn finalizes with `InterruptionCause::UserCancellation` and that **no
further provider request is issued**. The request count is the assertion that
matters: revision 2's design passes any test that only checks the turn stopped,
because it does stop — after one more model call. Timeout and provider failure
are separate cases in the same test module and *do* take the fallback, so the
three outcomes cannot be collapsed again without a failure.

**D3/3b — validity gate.** A summary that stops with `StopReason::MaxTokens`,
and an empty one, must each leave no checkpoint row and count as a failure. A
truncated-but-long summary is the adversarial case: it would pass a
reclaimed-bytes check, so a test that only asserts bytes reclaimed passes
against the defect.

**D3/3c — retry boundary.** A failing compactor must be attempted once, then not
again until history grows past the gap, then at a doubled gap, then disabled
after three consecutive provider or validation failures. A valid-but-ineffective
checkpoint is persisted, resets the failure streak, and waits for the base
growth gap without counting toward abandonment. A deferred attempt with no
model request does not spend a failure strike. The naive implementation retries
every request, so this test must be shown to fail against it.

**D5.** The corrected comment is not testable, but the escalation is: a
synthetic history with the incident's measured distribution (53% reasoning,
18% tool content) must show stage 1 failing to reach its target and stage 2
engaging — and then, with `Summarize`, not engaging.

**Code-derived mutations** — drawn from the source, not from the five defects
above, per the rule that the known-bug list is blind where the test is:

- the `safety` clamp endpoints, `1_024` and `8_192`
- `div_ceil` vs `/` in `overhead_tokens` (`context.rs:76`)
- `retention_cutoff`'s `break` placement relative to the accumulator
  (`context.rs:263`) — the off-by-one between "ten retained" and "ten
  considered"
- the `elidable[..cutoff]` slice bound (`context.rs:304`)
- `start.min(history.len() - 1)` and the `while start > 0 && role == Tool`
  rewind (`context.rs:404-405`)
- the `stub.len() >= content.len()` comparison operator (`context.rs:319`)
- the `div_ceil` in the chunked reclaim target (`context.rs:372`) — the
  expression whose misreading produced revision 1's invalid measurement

**Gates.** `cargo test --workspace` and `cargo fmt --check`, plus
`pluto-cli/AGENTS.md`'s UI unit tests, goldens, `repaint_invariants` sweep, and
the tmux real-terminal gate for the status-line, `/context`, and
transcript-record changes. Per `AGENTS.md`, **not** `cargo test -p pluto-engine`:
the `serde_json/preserve_order` feature-unification trap means a per-crate run
does not build what ships, and this work touches request serialization sizing.

## 5. What this plan does not do

- No live `GET /models` probe. The existing rejection (`runtime.rs:707-712`)
  still holds, and calibration makes it less attractive, not more: reported
  usage beats an advertised number.
- No per-request tokenization. Still needs each model's vocabulary.
- No `max_tokens` on user-facing requests. Deferred as a provider-contract
  change; only the engine's own summarization prompt bounds its output.
- No change to what `message_bytes` counts. Including `reasoning`
  (`context.rs:189`) is the subtle part and is already right — D5 is a
  consequence of that being right, not an argument against it.
- No cross-session persistence of calibration. Stated as a decision in Layer 2.
- No background compaction. Deferred until 3a has shipped.
