# `edit_file` benchmark results

This directory is optional live-model evaluation infrastructure, not part of
the `edit_file` runtime or the normal test gate. Running it may contact configured
providers and incur cost.

Measured claims about this tool are settled here, not in commit messages. A
commit message states a conclusion; it cannot be re-read as data, and nobody can
tell a real effect from noise in one.

## What a retained result is

Three files per run, copied out of the run directory:

| File | Holds |
| --- | --- |
| `manifest.json` | Commit, models, trials, endpoint, sampling, repro command |
| `results.tsv` | One row per trial: turns, edits, failures, bad-argument calls, rejection kinds |
| `verdicts.tsv` | One row per trial: `CORRECT` / `INCORRECT` against the oracle |

`tests/evals/edit_file/bench.sh` writes all three. **Never retain `events.jsonl`** —
it is the whole transcript, including whatever the provider echoed back, and it
is large. `tests/evals/edit_file/events_to_replay.py` converts one into a replayable
fixture when a specific trial needs re-examining; that conversion is the
reproduction path, not a stored artifact.

Per-trial rows are the point. An aggregate cannot be audited: a reader cannot
recompute it, cannot see the spread, and cannot tell which trials the effect
came from.

## Reproducing

```
tests/evals/edit_file/bench.sh --models <a,b> --trials 10
tests/evals/edit_file/bench.sh --report <run dir>  # re-print, with provenance
```

The binary is rebuilt every run. Three trials is the floor for believing any
difference; ten is what the sweeps below used, and ten is still not much.

## Results

### 2026-08, `fix/edit_tool` friction work — **aggregates only, not reproducible**

Recorded in commit `ce3ecb5`'s message. The per-trial outputs were **not
retained**, so these numbers cannot be audited, recomputed, or separated from
noise. They are listed because they are the only measurement the branch has, and
because the branch's own conclusion rests on them.

Paired 10-trial sweep, same fixture, before and after, two models:

| | Weaker model | Stronger model |
| --- | --- | --- |
| Failure rate | 56% → 56% | 18% → 18% |
| Turns | 117 → 123 | — |
| Correctness | 8/10 → 7/10 | 8/10 → 10/10 |

The schema `oneOf` was reverted on this evidence: null-filled calls went 11 → 20,
and `{"files": null}` specifically 2 → 7, against a change intended to reduce
exactly that.

What is missing, and what the manifest now captures for future runs: the model
and endpoint identifiers, sampling settings, the before/after commit ids, the
failure-category definitions the `fails` and `args_fails` columns use, and the
per-trial rows behind every percentage above.

**Read these as: no measured improvement for the weaker model.** 56% of 10
trials is 5.6 either way; nothing in that table survives a confidence interval.
The commit says as much: *"The branch's justification is the lost-update fix and
the correctness bugs, not measured turn savings."*

## What a benchmark can and cannot settle

Matching the evidence to the claim, since a completion-rate number cannot buy a
feature past its maintenance or correctness cost:

| Change | Justified by |
| --- | --- |
| Correctness fix | A reproduced defect, with a test that fails without it |
| Lenient model input | Benchmark evidence |
| Fuzzy application | Benchmark evidence **and** an explicit safety contract |
| Multi-file batching | Product need and consistency design, not turn savings |
| Structural warnings | Measured usefulness **and** a measured false-positive rate |

The deletion-hunk diagnosis fix is worth keeping even if it never appears in
twenty trials. Multi-file batching does not become maintainable because it
improves a completion rate.
