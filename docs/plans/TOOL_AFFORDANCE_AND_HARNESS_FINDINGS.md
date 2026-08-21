# Tool Affordance and Harness Findings

## Status
Not started. Findings from one live evaluation; no code has been written for any
item below. Ordered by value, not by effort.

## Where this comes from

A single paid run on 2026-08-21, immediately after the fs-contract and
convergence work in `AGENT_RUN_COST_CONTROLS_HANDOFF.md` landed (`060de45`). The
task was a real one: fix `pluto-tui`'s
`theme::tests::studio_role_lists_cover_every_shipped_role`, which passes under
`cargo test -p` and fails under `--workspace`, then audit the workspace for the
same `serde_json/preserve_order` assumption.

Model `deepseek/deepseek-v4-flash-0731` via OpenRouter, headless, workspace =
the repo itself. Event log: `pluto run --events`.

| | |
|---|---|
| model requests | 60 (hit the `--max-model-requests` cap) |
| tool calls | 80 |
| input tokens | 3,714,937 |
| served from cache | 3,492,608 (94%) |
| uncached | 222,329 |
| output tokens | 36,591 |
| active time | 12m 45s |
| tool failures | 6 |

It fixed the test correctly and did not finish the audit. The cap was the
binding constraint, so **nothing here is a claim about convergence** — the
run stopped for want of model requests, not progress.

The six failures, classified, because the split is the interesting part:

| Cause | Count | Nature |
|---|---|---|
| `edit_file`: "has not been read in this session" | 1 | Pluto tool contract (finding 2) |
| `read_file`: malformed path argument | 1 | model quality |
| `bash`: ordinary non-zero exit (`grep` no-match, stash) | 3 | not failures in any real sense |
| `bash`: "user denied host execution" | 1 | the approval boundary working |

So one contract failure and one model error in 80 calls. The `bash` exits are
counted as failures by the event log but are what a shell command returning 1
looks like; a consumer treating `status != "ok"` as "something is wrong" will
over-report. Worth considering whether a non-zero exit from `bash` should be
distinguishable from a tool that could not run.

Two properties of the shipped work were confirmed: the no-progress dimension
never fired across 60 requests of genuinely novel work (the false-positive
control that matters), and cache accounting made "3.7M input tokens" legible as
222k of full-price input, which no previous run could distinguish.

## Caveat that applies to everything below

One run, one model, one task. Finding 1 in particular may be specific to a small
fast model. Re-run against a stronger model before treating it as a Pluto
problem rather than a model problem. The evidence is recorded here precisely so
that comparison is possible.

## 1. `read_file` loses to `bash`, and that bypasses every guarantee

29 of 39 `bash` calls were file reads — `sed -n`, `head`, `tail`, `cat`,
`grep -n` — against 27 `read_file` calls. The model read through the shell about
as often as through the tool.

That is not a style preference. A read through `bash`:

- never reaches the read ledger, so it establishes no revision evidence and no
  visibility, which is what produced the one contract failure in this run;
- is invisible to `session_changes` and therefore to `/diff`;
- cannot benefit from the unchanged-file answer, so the bytes are resent;
- gets none of the tool's output limits, UTF-8 handling, or workspace
  confinement.

One call was `sed -n '600,800' pluto-tui/src/theme.rs` — missing the trailing
`p`, so it printed nothing. The model then re-read the same range with
`read_file`. It paid to use the worse path and got it wrong.

**Hypothesis worth testing before designing anything:** `read_file` has a
contract — a ledger, truncation rules, a metadata footer, a `force` flag — and
`bash` has none. Friction pushes traffic to the escape hatch. If that holds,
tightening the fs contract further moves *more* work to `bash`, not less, and
each tightening looks locally correct while making the aggregate worse.

**Open:** whether this reproduces on a stronger model; whether the fix is in the
tool descriptions, in the system prompt, in narrowing what `bash` is allowed to
do, or in accepting shell reads and teaching the ledger about them.

## 2. `edit_file` should probably capture its own revision

Observed sequence on `pluto-tui/src/theme.rs`:

```
7 ranged read_file calls, none with include_metadata
edit_file            -> "has not been read in this session"
read_file            -> whole file, include_metadata: true   (28 KB re-read)
edit_file            -> ok
```

The mechanism shipped in `060de45` works — the recovery read used
`include_metadata` and the edit went straight through. But the model reached for
it only *after* being refused. The tool description says to set it "on a ranged
read of a file you intend to edit", which asks the model to predict its own
future; it explores first and decides later.

`edit_file` already reads the file and computes `sha256_bytes(&bytes)` **before**
deciding to refuse. It is holding the revision at the moment it reports having
none. See the corrected rejected-alternative note in
`AGENT_RUN_COST_CONTROLS_HANDOFF.md`; the original reasoning against this does
not survive the evidence.

**Open:** what `edit_file` may grant itself. Revision evidence, clearly — it
scanned the bytes. Content visibility, clearly not — nothing was shown to the
model. Those are already separate facts in `ReadRecord`, so the distinction is
representable; the question is whether an anchor matched against bytes the model
never saw is safe enough, given `old_text must occur exactly once` is itself a
check against the real content.

## 3. The headless event contract is undocumented and inconsistently spelled

`ToolStatus::Err` serializes to `"error"` while `Ok` serializes to `"ok"`
(`pluto-cli/src/runtime/headless.rs`), and `docs/pluto.events.v2.schema.json`
has **no `tool_result` branch at all** — `status`, `name`, and `output` are
emitted but unspecified.

This is not hypothetical friction. The diagnostic written to evaluate this very
run filtered on `.status == "err"`, matched nothing, and reported zero tool
failures while a failure was occurring. A silently-empty filter reads exactly
like success.

**Fix:** document `tool_result` in the published schema, and either make the
wire string match the variant or state in the schema that it does not. Prefer
documenting over renaming — the strings are a persistence surface, and
`AGENTS.md` already warns that renaming one orphans existing streams.

## 4. Headless and the TUI resolve model and credentials from different config

The TUI resolves from top-level `default_model` plus `[providers.*]`. `pluto run`
resolves from `[runtime]`. Different sections, different `base_url` conventions
(`/v1` versus the full chat-completions URL — `chat_completions_url` normalizes
both, but the two config shapes still disagree).

A user with a working TUI gets `pluto run: model is required via --model or
[runtime].model` on their first headless run, which is what happened here. Worse
once both are configured: changing models in the picker leaves `[runtime]` stale
and headless silently keeps using the old one.

**Open:** whether `[runtime]` should fall back to `default_model` +
`[providers.*]`, or whether the two should converge on one representation.

## 5. Two headless tests cannot run under the sandbox, and the agent paid to find out

Two tests in `pluto-cli` write to the real `~/.pluto`; the sandbox denies that
path, so they fail for environmental reasons regardless of the code. The agent
spent several model requests correctly establishing that this pre-dated its own
changes.

`AGENTS.md` already requires that every hermetic run get its own workspace, state
directory, **and `HOME`** — the rule exists because
`headless_denies_missing_sandbox_and_records_the_reason` broke exactly this way
once before. It is evidently not applied to these two.

## 6. Batching is poor and only visible after the run is over

80 tool calls across 60 model requests: **1.33 calls per request**.

`BudgetUsage::calls_per_model_request` exists for precisely this, and its doc
comment says a run at one call per request "serialized work that could have been
batched, and raising the limit would only buy more of the same". That describes
this run. But the ratio appears *only* in the budget-exhaustion message, so it
is unavailable while there is still time to act on it.

**Open:** whether this belongs on the status line, in a mid-run notice at a
threshold, or in the system prompt as an instruction to batch.

## Reproducing

```
pluto run \
  --prompt-file <task> \
  --workspace   "$PWD" \
  --state-dir   /tmp/pluto-eval/state \
  --events      /tmp/pluto-eval/events.jsonl \
  --max-model-requests 60
```

Then, against the event log — note `status != "ok"`, not `== "err"`:

```
jq -r 'select(.kind=="tool_result" and .status!="ok") | .output' "$E" \
  | grep -c "has not been read in this session"

jq -r 'select(.kind=="tool_started" and .name=="bash") | .args' "$E" \
  | jq -r '.command' | grep -cE "sed -n|cat |head -|tail -|grep -n"

jq -s 'map(select(.kind=="usage"))
       | {requests: length,
          input: (map(.input_tokens)|add),
          cached: (map(.cached_input_tokens)|add)}' "$E"
```

## Related

- `AGENT_RUN_COST_CONTROLS_HANDOFF.md` — the work this evaluated, and the
  corrected rejected-alternative note behind finding 2.
- `AGENTS.md`, "Feature unification" — the bug class the eval task was about,
  and the reason the task existed.
