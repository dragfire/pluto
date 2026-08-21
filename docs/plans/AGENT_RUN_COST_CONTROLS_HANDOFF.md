# Agent Run Cost Controls — Handoff

## Status
**Workstreams 2 (tool-contract taxes) and 3 (stall detection) have shipped, plus
the token accounting both depend on. Workstreams 1, 4, and 5 are still
investigation and design only.**

What landed, and what it changes about the rest of this document:

- The read ledger now distinguishes *revision evidence* (Pluto scanned the file
  through EOF and knows its digest) from *content visibility* (the model was
  actually shown the bytes). `ReadRecord` carries both; `ReadEvidence` in
  `pluto-engine/src/tools/context.rs` says which a call establishes.
- `include_metadata: true` on a **ranged** read now captures the revision
  server-side, so `edit_file` accepts the path without a whole-file re-read and
  without the model transcribing 64 hex characters. This is the "read ledger"
  and "digest UX" bullets under item 2, and it removes the tax at its source:
  a plan naming a dozen paths no longer costs a full-file read per path before
  the first edit. No new tool flag was added — `include_metadata` already
  forced the EOF scan, so a second `capture_revision` flag would have been two
  spellings of one concept.
- A mismatched `expected_sha256` is now told apart from a genuine conflict: when
  the session's record matches what the file hashes to right now, the file
  demonstrably has not changed and the message says *mistyped digest, not a
  concurrent edit*. Both incident digest failures were single adjacent
  transpositions reported as conflicts, which is what sent the agent hunting a
  writer that did not exist.
- The fs tool inputs accept the camelCase spellings (`oldText`, `startLine`,
  `absolutePath`, …) as serde aliases, and `read_file`/`write_file` gained
  `deny_unknown_fields` to match `edit_file`. `content` deliberately has **no**
  `text` alias: that is a guess at a different tool's schema, not a spelling of
  this one's field.

Guards: `tools::fs::regression_seeds` (ten named tests, one of them added
because a code-derived mutation slipped past the other nine) and the extended
stateful sweep in `tools::fs::model_invariants`, which now asserts revision and
visibility separately. The sweep found two real defects during implementation —
a scan that erased visibility it had not granted, and a one-line window that
does reach EOF and therefore does know the revision.

No profiling or benchmark change was needed: the workloads in
`pluto-cli/src/ui/profile.rs` and `bench.rs` drive `AgentEvent` with
pre-rendered tool names and output, and never deserialize fs tool arguments or
touch the read ledger. This change adds no interaction, render state, hot-path
allocation, or repaint volume.

### Token accounting

Provider usage is now `u64` end to end and carries the cache breakdown:
`prompt_tokens_details.cached_tokens` and `cache_write_tokens`, parsed from the
final streaming usage event and surfaced on `AgentEvent::StreamUsage`,
`BudgetUsage`, and the headless `usage` record. Both counters travel on ordinary
completed requests, not only on budget exhaustion — the run that most needs a
caching diagnosis is the one that never hits a limit. The nesting was verified against OpenRouter's published usage
accounting format, not inferred.

Cached input is **diagnostic, not discounted**: `max_total_tokens` still counts
it at full weight, because the budget measures how much work a turn causes, not
what it costs. Splitting it out is what makes the incident's central question
answerable at all — 53.8M input tokens against a 386.8k context is either a
caching failure or an expensive convergence failure, and one number cannot say
which.

### Convergence

`BudgetKind::NoProgress` is a fourth dimension inside the existing
`PromptTurnBudgetTracker`, not a parallel subsystem. It counts consecutive model
requests since the last *observable progress*, where progress is a successful
tool call whose fingerprint (tool name + canonicalized arguments) has not
already succeeded this prompt turn. Failures are not progress; repeats are not
progress; a user steer resets the counter, because a steer is the correction the
limit exists to ask for.

Fingerprints are 64-bit hashes held in memory for the prompt turn and never
logged, persisted, or put in an event — tool arguments routinely carry file
contents and can carry secrets.

Defaults to 12, on for every provider, because it is derived from tool dispatch
that Pluto observes directly rather than from anything a provider reports.
Configured as `max_no_progress_model_requests = <n>`, or `= false` to switch the
dimension off — `Option<NonZeroUsize>` alone gives TOML no way to say "none", so
the `false` spelling is what makes the default-on limit actually disableable. A
warning fires at half the limit so there is room to intervene before the stop.
Termination goes through the existing single exit, so the run lands in `Idle`
with a durable `InterruptionCause::BudgetExhausted(NoProgress)` whose annotation
tells the model what to do differently — the "inject a corrective instruction"
idea, using machinery that already existed.

### Visibility carries only across a pre-image that was seen

`ReadEvidence::Carried` names the digest the mutation actually started from, and
carries visibility only when that matches what was visible. Carrying on the flag
alone was transitive through content nobody saw: read a file whole, let another
process rewrite it, append — and the result inherited visibility from a record
describing bytes that were gone, so the next read answered "unchanged" and
withheld the substitution. `expected_sha256` opened the same path through
`edit_file`, since it satisfies the trust gate for content the session never
read. Both are guarded in `tools::fs::regression_seeds`.

**What this deliberately is not:** a modal that pauses mid-run with
Continue/Steer/Stop. `AwaitingApproval` looked like the state to reuse, but
every field of it is tool-call-shaped (`request_id: ToolCallId`,
`calls: Vec<ToolCall>`, per-call `GrantResolution`) and `ApprovalDecision` is
about grant *lifetimes*. Representing "the run is not converging" there would
mean inventing a synthetic tool call. Stopping into `Idle` already gives the
user the same three choices — retype, steer, or walk away — without a second
waiting state.

### Not done, and why

- **No token-denominated request ceiling.** `[[agents]] max_history_bytes`
  already is one, with a validated minimum, and `automatic_bytes` already sizes
  from the real window. A second knob in different units would be two answers to
  one question. Note also that a low fixed ceiling is actively harmful here:
  `context.rs` records that "a budget far below the window turns exploration
  into a loop", which is the failure being fixed, not a fix for it.
- **The silent fallback is gone rather than fixed.** It lived only in
  `history_budget_bytes`/`history_budget_tokens`, two public functions with no
  callers anywhere in the workspace. Substituting `DEFAULT_MAX_HISTORY_BYTES`
  for an irreducible window was worse than the failure it hid — 128 KB is
  *larger* than a 2k-token window can carry. The live path already returns a
  typed configuration error; that path now has a test.
- **No durable per-request metrics table.** There is no session deletion
  lifecycle to hang retention off — the only `DELETE FROM` in `store/sqlite.rs`
  targets expired permission grants — and no prompt-turn identifier exists in
  the schema. That is its own piece of work, not a detail of this one.

### Profiling gate

No profiling or benchmark change was needed. The workloads in
`pluto-cli/src/ui/profile.rs` and `bench.rs` drive `AgentEvent` with pre-rendered
tool names and output; they never deserialize fs tool arguments, touch the read
ledger, or exercise the budget tracker. Nothing here adds a user interaction, a
render state, a hot-path allocation, or repaint volume — `NoProgress` renders
through the same notice path as the three existing exhaustion messages, and the
`BudgetExhausted` bench workload already covers it.

### Still unverified

The failure counts in the table below have **not** been re-verified against the
session store. Re-run the SQL in "Reproducing the evidence" before citing or
correcting them.

## The incident this comes from

On 2026-08-19 a `/diff` implementation run (session
`7a5fe847-9867-4fd1-a6a2-dd173fe24c40`, model
`openrouter/deepseek/deepseek-v4-flash-0731`) was interrupted by hand at
**53.8M input tokens / 386.8k context**. The same run had been at **29.4M** with
the engine compiling and most tests passing. The work that actually remained was
six mechanical items, closed afterwards in roughly twenty tool calls:

- five palette goldens (one added `/diff` row each),
- one `commands().len()` 13 → 14 assertion,
- one `mock_headless` assertion reading `event["event"]["kind"]` where the
  harness exposes `event["kind"]`,
- one real defect: ledger keys were not canonicalized, so on macOS
  (`/var` → `/private/var`) `strip_prefix(workspace_root)` failed and every
  outcome degraded to `Unreadable` instead of `PathGone` / `TooLarge`,
- four clippy lints and `cargo fmt`.

**The 24M tokens between 29.4M and 53.8M produced none of it.** That is the
problem to solve. Note what it is *not*: the run was not near the 1.05M context
window, and no budget was exceeded. It stopped making progress and nothing —
not the agent, not the harness, not the status line — noticed.

## Reproducing the evidence

The session store is `~/.pluto/pluto.db`. Always pass `-readonly`; Pluto may be
running. Note there is **no timestamp column** on `messages` — `id` is the only
ordering.

Tool error breakdown for a session:

```sql
select id, tool_status, substr(replace(content, char(10), ' '), 1, 200)
from messages
where session_id = '<id>' and tool_status = 'err'
order by id;
```

Tool frequency (note the flat JSON shape: `$.name` / `$.args`, **not** the
OpenAI-style `$.function.name`):

```sql
select json_extract(tc.value, '$.name') tool, count(*)
from messages m, json_each(m.tool_calls_json) tc
where m.session_id = '<id>'
group by 1 order by 2 desc;
```

Context weight by role:

```sql
select role, tool_status, count(*), sum(length(content))
from messages where session_id = '<id>' group by 1, 2 order by 4 desc;
```

For the incident session this yields 142 tool calls, 15 failures (11%), and
913 KB of successful tool output resident in context.

## The 15 failures, classified

| Cause | Count | Nature |
|---|---|---|
| `has not been read in this session` | 6 | Pluto tool-contract friction |
| SHA-256 digest transcription | 4 | Pluto tool-contract friction |
| `oldText` instead of `old_text` | 2 | model quality |
| stale edit anchor | 1 | model quality |
| directory passed to `read_file` | 1 | model quality |
| bad path | 1 | model quality |

Ten of fifteen are Pluto's contract, not the model's competence.

The digest failures deserve emphasis because the error message actively
misleads. Both reported `SHA-256 conflict`, and both differ from the expected
digest by a single adjacent transposition:

```
pos 60,61   expected 'b','f'   found 'f','b'
pos 57,58   expected 'e','f'   found '7','e'
```

The files were not modified. The tool told the agent a concurrent edit had
occurred, and the agent went looking for one.

## Workstreams

Ordered by (value ÷ effort). Each needs the design pass AGENTS.md requires —
state the boundary, the variation point, and the failure modes before editing.

### 1. Per-agent model routing
Config plumbing, no new mechanism. `plan` on flash converged cleanly at 2.02M;
`build` on flash produced every model-quality failure above. Since each
malformed edit costs a full context resend, model error rate *is* a cost
multiplier. Likely the highest value-per-hour item here.

**Open:** where this lives in `config.toml`, and interaction with the existing
`/model` selection and its persistence.

### 2. Tool-contract taxes (10 of 15 failures) — **shipped**

The open question was "whether the read guard can be satisfied without a full
re-read." It can, and the answer was already latent in the code: `trust.rs`
noted that "a window says nothing about the rest of the file, but a whole-file
digest the caller can state does." The guard never actually needed the model to
*see* the file — it needed Pluto to *know the revision*. Those were one bit, and
splitting them satisfies the guard from a ranged read.

The rejected alternatives, so they are not re-proposed:

- *Prewarm the ledger from paths in the initial prompt.* Grants evidence for
  bytes nothing has read, which is the exact thing the guard exists to refuse.
- *Have `edit_file` read the file itself.* **This rejection was wrong, and the
  live evaluation on 2026-08-21 disproved it — see
  `TOOL_AFFORDANCE_AND_HARNESS_FINDINGS.md`.** The reasoning was "removes the
  error but not the cost". The cost is paid anyway: the observed recovery from a
  rejection was a full whole-file re-read, which is strictly more expensive than
  the read `edit_file` already performs internally *before* it decides to
  refuse. It computes `sha256_bytes(&bytes)` and is holding the revision at the
  moment it reports having none. The second half — that this drops the
  staleness check — does not follow either: the check compares a digest against
  bytes just read, and reading them in `edit_file` rather than in a prior
  `read_file` does not change what is compared. What it would genuinely give up
  is *content visibility*, which is now a separate fact from revision evidence
  and can simply not be granted. Treat this as open, not settled.
- *Persist the ledger across sessions keyed by digest.* Evidence would outlive
  the conversation that justified it; a new session would vouch for content no
  longer in any context.

See the Status block for what actually landed.

### 3. Stall detection — **shipped**

The four open questions, answered:

- *What counts as progress?* A successful tool call not already made this prompt
  turn. Novelty is per call, so exploration stays free — every read of a new
  path counts. The "3 consecutive tool errors" heuristic sketched here was
  dropped: it fires on a run recovering correctly from three unrelated errors
  and misses the incident's dominant case, which was *successful* repeated
  reads.
- *Halt, or inject a prompt?* Both, and they are the same mechanism.
  `InterruptionCause::annotation()` already writes a durable note into history
  explaining why work stopped; the `NoProgress` annotation tells the model to
  state what is left and what is blocking it, and not to re-issue calls already
  made.
- *Where does it live?* `pluto-engine/src/agent/budget.rs`, as a `BudgetKind`
  beside the other three. The CLI only renders the resulting event.
- *What if the detector is wrong?* The counter resets on any novel success and
  on any steer, the default is deliberately generous, and a warning precedes the
  stop. The regression suite includes a false-positive control — 25 novel reads
  in a row, same tool, which must never warn or stop.

### 4. Gate-as-terminator
The deepest issue: "am I done?" was left to model judgment on a 386k context,
when `cargo test -p pluto-cli` could have answered it in 15 seconds. A
configured done-check command that the agent must run, with a passing result
ending the session, converts completion from judgment into an exit condition.

**Open:** this changes what ends a session, so it needs its own plan. How does it
interact with `/diff`, cancellation, and budget termination? What happens when
the check never passes — an infinite loop is the obvious failure mode, and the
worst one.

### 5. Automatic compaction on a context threshold
At 386.8k each turn resent roughly a quarter-million tokens, mostly the 913 KB
of accumulated tool output. `/compact` already exists; this is a threshold and a
trigger, not a new capability.

**Open:** threshold value, and whether it is a hard trigger or a prompt.
Compaction losing the read-ledger state is *not* open: `TrimOutcome::
elided_tool_calls` already drives `ExecutionContext::forget_call`, and the
revision-only reads added by item 2 carry their artifact for the same reason, so
elision drops their evidence too.

## Framing for whoever picks this up

Items 1 and 2 reduce the *rate* of waste. Items 3 and 4 cap its *duration*.
Items 2 and 3 are done. Item 1 is a config line and is now the cheapest thing
left; item 4 still needs its own plan; item 5 is partly obsoleted, since
compaction already exists, is already switchable via `[context]`, and already
invalidates the read-ledger evidence item 2 depends on.

Do not implement a bare token ceiling and call this done. It would have
truncated the incident run at an arbitrary point with no diagnosis, and it fires
identically on a run that is making perfect progress.

## Related

`docs/plans/SESSION_DIFF_PLAN.md` is the plan the incident run was implementing;
it is a good specimen of the plan-doc-drives-fresh-session pattern that causes
the read-ledger tax in item 2.
