# Context Efficiency Plan

## Status

Shipped, with its fixed 1 MiB derived-budget and budget-denominator decisions superseded by model-aware context planning. The status meter now reports the raw resolved model window; automatic compaction reserves output and request overhead, while `[context] compaction = "off"` sends complete durable history. Explicit agent `max_history_bytes` limits remain authoritative. The one-off offline replay harness and anonymized corpus were later retired; property and stateful tests remain the active regression coverage.

## Status

All three phases implemented, plus a fix for a trap the two of them created together, an offline
replay harness, and a 12-run live A/B — neither of the last two in the plan.

The mechanism is verified in production: the old build drops messages where the new build elides
tool results, 3 runs against 3. **The savings are not verified**, and one part of the original pitch
is refuted — input tokens *per call* went up, not down, because elision retains what dropping threw
away. Total-token savings remain unmeasured: at n=3 the variance between runs of one build swamped
the difference between builds. See Verification.

Four things the code corrected in the plan as written:

- **The chunk reduction was wrong and is dropped.** At `budget / 8` the trim target advances after
  three ordinary appends, which is the per-call prefix change the chunking exists to prevent;
  `the_window_start_holds_still_while_messages_are_appended` fails on it. `chunk` stays `budget / 2`.
  Elision, not a finer chunk, is what makes the reclaim gentle.
- **Retention needs a byte bound, not just a count.** Ten retained 64 KB results are 640 KB — more
  than the whole request on a small budget. Retention that cannot fit the budget leaves elision
  unable to reach its target, and the drop path then removes the stubs anyway, losing the reasoning
  trail *and* the output. Retention is now bounded by both `RETAINED_TOOL_RESULTS` and
  `budget / RETAINED_TOOL_RESULT_BUDGET_SHARE`.
- **Phases 1 and 2 deadlocked.** Eliding a `read_file` result leaves a stub saying "re-run the call";
  the ledger answered that re-run with "unchanged, the earlier read still stands" — pointing at the
  stub. `trim_history` now reports the paths whose reads it elided and the runner clears them from
  the ledger. Two features that are each correct alone can compose into a trap; the guard is
  `eliding_a_read_reports_its_path_so_the_ledger_can_forget_it`.
- **The ledger belongs on `ExecutionContext`, not keyed by turn.** The plan proposed recording
  `last_read_turn`. The turn number is not reachable from a tool, and it is not what matters — the
  digest is. The record is `path -> (sha256, lines)`.

## Context

Measured over `~/.pluto/pluto.db` (5.8 MB of conversation across 34 sessions; an early query said 13
because it dropped sessions its grouping missed):

| Metric | Value |
| --- | --- |
| Conversation bytes that are tool results | 5,740 KB / 5,816 KB (98.7%) |
| Conversation bytes that are assistant reasoning + text | 72 KB (1.2%) |
| Bytes returned by `read_file` | 4,959 KB |
| ...that re-read a path already read in the same session | 2,491 KB (50%) |
| `read_file` calls that were redundant repeats | 206 / 435 (47%) |
| ...counted the way the ledger actually decides (same path *and* identical bytes) | 126 / 331 whole-file reads (38%) |
| Reads issued whole-file (no `start_line`/`end_line`) | 331 / 435 (76%) |

`pluto-cli/src/ui/model.rs` was read 28 times in session `72a32e10`; `pluto-cli/src/ui/command.rs`
13 times. Half of all tokens ever spent were content the agent had already been shown and lost.

Three sound decisions compose into a failure:

1. `tools/fs/read.rs:53-58` tells the model whole-file reads are "the normal usage" and "safe at any
   size" — correct advice for a large window, and it produces 64 KB tool results.
2. `trim_history` (`pluto-engine/src/agent.rs:1436`) drops whole messages from the front in
   `budget / 2` chunks, to hold the prompt prefix still between trims so the cache keeps hitting.
   The rationale is sound; the granularity is not. One overflow byte evicts half the budget.
3. Nothing distinguishes a *re-derivable* tool result (the file is still on disk) from
   *irreplaceable* assistant reasoning. The trim discards both, and by volume it is almost entirely
   discarding the former to make room.

The observed failure mode: trim drops old reads -> model re-reads -> 64 KB re-enters -> overflow ->
trim drops more. It also causes `edit_file` failures, since `old_text` is matched against a file the
trim removed from view (observed in session `98183cfa`).

Goal: cut tokens per task roughly in half without reducing what the agent knows, and eliminate the
re-read loop.

## Phase 1 — Elide instead of drop (the main lever) — DONE

In `trim_history`, replace front-draining with front-**eliding** for `Role::Tool` messages: keep the
message and its `tool_call_id`, replace `content` with a compact stub naming the call that produced
it and how to recover it:

```
[elided by trim: read_file pluto-cli/src/ui/model.rs (63 KB, sha256 3f9a…) — re-read if needed]
```

Reclaims 98.7% of the bytes while retaining the full decision trail. Only fall back to dropping whole
messages when eliding every tool result still exceeds budget.

**Cache cost is unchanged.** Rewriting the content of message *N* and draining message *N* invalidate
the prompt prefix from exactly the same point. The chunking/anchoring rationale in the comment at
`agent.rs:1445-1455` carries over verbatim: elide in front-anchored chunks so the boundary holds still
between trims.

Because each elision recovers far more bytes per message touched, reduce `chunk` from `budget / 2` to
`budget / 8`. Fewer catastrophic evictions, and the prefix still holds still across many turns.

`pinned_prompts` is unaffected. Do not elide the most recent *N* tool results (start with 10) — the
working set is almost always recent, and eliding it would re-create the loop at small scale.

Files: `pluto-engine/src/agent.rs` (`trim_history`, `message_bytes`, and the tests at 1639-1720 —
in particular the prefix-stability proptest, which must still pass unchanged).

## Phase 2 — A session read ledger — DONE

Track, per session, `path -> (sha256, line_count, last_read_turn)` for every `read_file`. On a repeat
read of an unchanged path, return the digest and a pointer to the earlier turn instead of the bytes:

```
pluto-cli/src/ui/model.rs is unchanged since you read it at turn 12 (sha256 3f9a…, 1043 lines).
Content omitted. Pass force: true to read it again.
```

If the digest differs, return the content normally — the file genuinely changed, and that is the case
worth paying for. `include_metadata` already computes sha256 (`tools/fs/read.rs:33-39`), so the
hashing primitive exists.

This directly targets the 47% redundant-call figure, and it composes with Phase 1: even after a stub
elides the content, the ledger keeps the agent from blindly re-pulling it.

Files: `pluto-engine/src/tools/context.rs` (ledger on `ExecutionContext`), `tools/fs/read.rs`.

## Phase 3 — Bias reads toward ranges — DONE

76% of reads are whole-file, and `read.rs:53-58` explicitly asks for that. Once Phases 1-2 land, soften
it: keep whole-file reads correct and safe, but stop calling them the default for large files. Suggest
`search_files` to locate, then a ranged read around the hit. Do not add a hard size gate — a wrong
guess at the range costs two round-trips, which is worse than one large read.

Sequence this last: it is a prompt-shaped change whose effect is only measurable once the memory loss
is fixed.

Files: `pluto-engine/src/tools/fs/read.rs` (description only).

## Verification

### Done

- The gates below, on every commit.
- Historical offline replay against an anonymised corpus of the same sessions. At a 256 KB budget:
  messages lost 19,988 -> 1,045 (95%
  fewer), reasoning traces carried into requests 5,950 -> 12,345, and 38% of whole-file reads
  identified as unchanged repeats worth 1.9 MB. Request *size* barely moves (3-6%, negative at large
  budgets) because both algorithms trim to the same budget — elision changes what the bytes are, not
  how many.
- The profiling-gate question about the status-line meter: `Screen::context_tokens` is the
  provider-reported prompt count for the last call (`pluto-cli/src/ui/model.rs:501-504`), derived
  from nothing this plan touched. No renderer change, and none was needed.

### Live A/B, 12 headless runs — mechanism confirmed, savings not

Run with `pluto run` against `opencode/deepseek-v4-flash-free`: two builds (`c15ff2d`, before
elision and the ledger, vs `HEAD`), two tasks (read-only exploration, small code change), three runs
each, interleaved, isolated workspace and state dir per run, 128 KB budget.

**Confirmed — the mechanism swapped in production, 3/3 against 3/3.** On the exploration task every
old-build run reported `dropped 9..14 earlier messages`; every new-build run reported
`elided 2..10 earlier tool results`. That is Phase 1 doing exactly what it was built to do, against a
real model, not a fixture.

**Confirmed — and it contradicts the original pitch.** Input tokens *per LLM call* went **up**:
16,224 -> 19,303 (edit) and 16,667 -> 18,832 (explore). Elision retains stubs and reasoning where
dropping retained nothing, so the request is slightly larger, exactly as the offline replay
predicted. Elision buys retention, not smaller requests.

**Not demonstrated — total token savings.** Between-run variance at the same build swamps the
difference between builds:

| Task | Old input tokens (per run) | New input tokens (per run) | Mean delta |
| --- | --- | --- | --- |
| explore | 99k / 186k / 115k | 72k / 161k / 124k | -10.6% |
| edit | 265k / 291k / 190k | 322k / 399k / 32k | +0.9% |

At n=3 with that spread, neither number means anything. Do not cite them.

**Weak signal — repeat reads on the edit task** fell 19.7% -> 9.4% of whole-file reads (bytes
7.3% -> 4.0%), but the ledger's own notice fired only **once** across all six new-build runs. Most of
the difference is the model taking a different path, not the ledger short-circuiting a read.

**Why it is underpowered, and what would fix it.** These sessions ran 20-41 messages; the corpus
sessions that produced the 38% re-read rate ran up to 296. The re-read loop is a *long-session*
phenomenon — a short task neither fills the budget repeatedly nor revisits files. The exploration
task never re-read a file at all, on either build, so it could not exercise the ledger. A real answer
needs tasks large enough to produce 100+ message sessions, and more than three samples.

### Outstanding

A 12-run live A/B (above) confirmed the mechanism but did not close these: its sessions were too
short — 20-41 messages against corpus sessions of up to 296 — to reproduce a phenomenon that only
appears in long ones. Closing them needs tasks that produce 100+ message sessions and more than three
samples per side.

- Redundant `read_file` ratio (baseline 38% by the ledger's own rule) — target under 10%.
- Re-read bytes as a share of `read_file` bytes (baseline 50%) — target under 15%.
- Tool-result share of conversation bytes (baseline 98.7%) — expect a large drop after Phase 1.
- Total input tokens for a fixed task. Measured, inconclusive: between-run variance at one build
  swamped the between-build difference at n=3. The harness for this exists — `scratchpad/ab/` pattern:
  two builds via `git worktree`, `pluto run --state-dir` per run, token totals from the `usage`
  records in `--events`. Re-run it with longer tasks rather than rebuilding it.

Plus the existing gates:

- `cargo test -p pluto-engine` — the `trim_history` tests and the prefix-stability proptest at
  `agent.rs:1693-1720` are the ones that matter; a passing proptest is the evidence that Phase 1 did
  not break prompt caching.
- `cargo test -p pluto-cli`, `cargo check -p pluto-cli --all-targets`,
  `cargo clippy -p pluto-cli --all-targets -- -D warnings`, `cargo fmt --check`.

## Profiling gate

No profiler change expected. All three phases are engine-side, on the request-assembly and tool-execution
paths — not UI state transitions, rendering, input handling, or registry traversal. `ui/profile.rs` and
`ui/bench.rs` do not exercise `trim_history` or the tool registry's fs tools.

One UI-visible consequence to check: the status-line context meter reads `history_budget_tokens`
(`agent.rs:1381-1387`). Elision changes how quickly the meter fills but not its denominator, so no
renderer change is required — confirm the meter still moves monotonically within a turn.

## Rejected alternatives

- **Raise the budget.** Treats the symptom. The re-read loop reappears at any budget, just later, and
  it costs real money per turn on hosted models.
- **Summarize dropped history with an LLM call.** Adds latency and a failure mode on the critical
  path. Elision is deterministic and free; revisit only if elision proves insufficient.
- **Drop the chunking and trim exactly to budget.** Invalidates the prompt prefix on every single
  call. The comment at `agent.rs:1445-1455` is right that this is ruinous for local-model prefill.
