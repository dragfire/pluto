# 09 — Evaluation Gate

**Source doc:** §36, §49, §42 Phase 8 · **Depends on:** 08 · **Deliverable:** a go/no-go decision

This is the document the whole program exists to reach. §36: *"Do not assume the new architecture
wins."* §49: *"The strongest proof is not retrieval quality by itself. The strongest proof is improved
end-to-end coding task performance."*

**Commit the success criteria below to the repo before running the comparison.** A threshold chosen
after seeing results is not a threshold.

---

## The comparison

01's harness, unchanged, with two variants over the same tasks, same model, same pinned revs:

| Variant | `--tools` |
|---|---|
| `baseline` | `read_file,list_directory,write_file,edit_file,search_files,bash` |
| `explore` | the above **plus** `explore_search,explore_inspect,explore_references,explore_neighbors,explore_read` |

The explore variant keeps the original tools (§5, §40) and gets 08's system-prompt guidance via
`--system-prompt-file`. Removing grep would measure a different, less interesting question.

`--repeat 5` minimum. LLM nondeterminism at `--repeat 3` on 20 tasks is not enough to separate a 15%
effect from noise; report medians with interquartile range and never a single sample.

### A third variant worth running

| `baseline-guided` | baseline tools, but with 08's prompt guidance rewritten for `search_files` |

This isolates a real confound: if the explore variant wins, is it the engine, or is it that anyone
told the agent to search before reading? Without this arm, a prompt-engineering win gets attributed
to six phases of infrastructure. It costs one more arm and is the single most valuable addition to
the experiment.

---

## Metrics

01's `RunMetrics`, aggregated. §36's table:

| Metric | Direction | Weight |
|---|---|---|
| `source_bytes_loaded` | ↓ | **primary** |
| `files_opened_irrelevant` | ↓ | **primary** |
| relevant file in top 3 reads | ↑ | **primary** |
| task success rate | ↑ | **gate** (must not regress) |
| tool calls total | ↓ | secondary |
| time to first relevant file | ↓ | secondary |
| input + output tokens | ↓ | secondary |
| wall-clock latency | ↓ | secondary, informational |

§36 singles out `irrelevant source tokens / task` as the metric the architecture should
*substantially* reduce. That is the primary, and everything else is context for interpreting it.

---

## Pre-committed criteria

**Ship it (proceed to default-on) if all hold:**

- `source_bytes_loaded` median drops **≥ 30%** vs `baseline`
- `files_opened_irrelevant` median drops **≥ 30%**
- task success rate is **not worse** by more than 1 task out of 20
- wall-clock latency does not more than double
- the win survives against `baseline-guided` at **≥ 15%** on the primary metric

**Iterate (one bounded round, then re-gate) if:**

- primary metrics improve 10–30%, or
- the engine wins on retrieval but loses on success rate — meaning the agent is finding the right
  files and then doing worse with them, which is a prompt/format problem, not an engine problem

**Stop, and say so in writing, if:**

- primary metrics improve < 10%, or
- `baseline-guided` matches the explore variant — the win was prompt guidance, and the guidance is
  three lines that can ship on its own
- success rate regresses materially

Stopping is a real outcome with a real deliverable: the guidance ships, the engine is archived with
this document explaining why, and documents 10–11 are never built. §36 exists to make this outcome
possible, and it is worth more than a grudging default-on.

---

## Diagnosis when it doesn't win

Aggregate metrics say *whether*. 07's traces (§35) say *why*. Per-task, correlate the failure mode:

| Symptom in traces | Diagnosis | Next document |
|---|---|---|
| Search returns the right files, agent reads other ones | Result formatting or ranking order; §17 reasons unconvincing | Iterate on 05/08 |
| Search never surfaces the right file at any rung | **Routing failure** | 10 (semantic routing) |
| Right file found, `references` misses real callers | **Resolution failure** | 11 (LSP/SCIP) |
| Ladder climbs to rung 5 on most queries | `is_good_enough` too strict, or working set not seeding | Tune 05 |
| Agent ignores explore tools | Tool descriptions | Iterate on 08 |
| Wins on Rust tasks, loses on the TS fixture | Expected — single-language V0 | Not a failure |

This is the branch point for 10 vs 11. Building either without this evidence is exactly the mistake
§18 and §38 warn against — RAG and compiler indexes are expensive accelerators for problems you must
first demonstrate you have.

### Sensitivity analysis

Before concluding, re-run offline (no LLM calls) against the recorded traces:

- 05's `is_good_enough` threshold — the biggest single lever on the primary metric
- §16's ranking weights, which §16 itself says are arbitrary at first
- 06's confidence thresholds
- budget sizes from §22

If a modest parameter change moves the result across a criterion boundary, the experiment is
underpowered — report that honestly and add tasks rather than picking the flattering setting.

---

## Deliverables

1. `bench/report-09.md` — §36's table, both (three) variants, medians and IQR, per-task breakdown.
2. `bench/results-09.json` — raw metrics, committed, so later work can re-analyze without re-spending.
3. A written decision, in this file, dated, naming which branch was taken and why.
4. If iterating: a specific, bounded list of changes and a re-gate date.
5. Calibration data for 06's confidence scores — the table there was hand-guessed and this is the
   first opportunity to check it against labeled outcomes.

## Verification

1. **The harness is honest.** Run `baseline` against itself as two variants. Any difference is noise
   or a bug in the runner; quantify it — this number is the experiment's noise floor and every
   reported effect must exceed it.
2. **Task suite isn't rigged.** Have someone who did not write 01's tasks review them for bias toward
   structural search. Tasks whose answers are best found by grep must be well represented; a suite
   without them proves nothing.
3. **Determinism of scoring.** Re-run `metrics.rs` over the same JSONL; assert identical output.
4. **Cost is recorded.** Total tokens and dollars for the comparison, reported alongside results.

## Out of scope

No new engine features. This document measures what exists; changing the thing being measured while
measuring it is how a gate stops being one.
