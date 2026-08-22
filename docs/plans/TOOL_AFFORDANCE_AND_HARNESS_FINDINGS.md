# Tool Affordance and Harness Findings

## Status
Implemented. The tool descriptions now route workspace reads through the
ledger-aware tools; rejected edits retain revision-only evidence without
claiming visibility; `tool_result` statuses are published in the v2 schema;
headless runs resolve the shared model catalog and credential policy; in-process
headless tests isolate `HOME`; and built-in agents receive batching guidance.
The implementation is covered by focused regression tests. Validation is
complete with the workspace, CLI/TUI, mock-headless, all-target, clippy, and
format gates. Ordered by value, not by effort.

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

**Decision:** steer workspace reads through the ledger-aware tools in the
`read_file`, `search_files`, and `bash` descriptions, and reinforce the same
boundary in the built-in agent prompt. `bash` remains available for commands
that are not workspace reads; shell output is not retroactively treated as
ledger evidence. A stronger-model comparison remains useful, but is not needed
to make the contract explicit for every model.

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

**Decision:** a rejected `edit_file` records revision-only evidence from the
bytes it already scanned, while keeping `visible` false. It still refuses the
edit, so an anchor is not silently authorized by unseen content; the model can
retry with a known anchor or call `read_file` when it needs visibility. The
revision evidence avoids the redundant whole-file read when the model already
knows the intended anchor, and the failed edit carries its path so history
trimming can revoke that evidence like any other tool artifact.

## 3. The headless event contract is undocumented and inconsistently spelled

`ToolStatus::Err` serializes to `"error"` while `Ok` serializes to `"ok"`
(`pluto-cli/src/runtime/headless.rs`), and `docs/pluto.events.v2.schema.json`
has **no `tool_result` branch at all** — `status`, `name`, and `output` are
emitted but unspecified.

This is not hypothetical friction. The diagnostic written to evaluate this very
run filtered on `.status == "err"`, matched nothing, and reported zero tool
failures while a failure was occurring. A silently-empty filter reads exactly
like success.

**Decision:** document `tool_result` in the published schema with the emitted
`"ok"`, `"error"`, and `"cancelled"` statuses. Keep the existing wire strings;
they are a persistence surface, and renaming them would orphan existing
streams.

## 4. Headless and the TUI resolve model and credentials from different config

The TUI resolves from top-level `default_model` plus `[providers.*]`. `pluto run`
resolves from `[runtime]`. Different sections, different `base_url` conventions
(`/v1` versus the full chat-completions URL — `chat_completions_url` normalizes
both, but the two config shapes still disagree).

A user with a working TUI gets `pluto run: model is required via --model or
[runtime].model` on their first headless run, which is what happened here. Worse
once both are configured: changing models in the picker leaves `[runtime]` stale
and headless silently keeps using the old one.

**Decision:** when endpoint flags are absent, headless resolution uses the
shared model catalog and provider configuration used by the TUI. The explicit
headless endpoint flags remain an override for scripts, while `[runtime]`
continues to supply budgets and the legacy endpoint fallback when no catalog
model is selected. Missing catalog entries, endpoints, or credentials now
produce configuration errors rather than silently selecting stale values.

## 5. Two headless tests cannot run under the sandbox, and the agent paid to find out

Two tests in `pluto-cli` write to the real `~/.pluto`; the sandbox denies that
path, so they fail for environmental reasons regardless of the code. The agent
spent several model requests correctly establishing that this pre-dated its own
changes.

`AGENTS.md` already requires that every hermetic run get its own workspace, state
directory, **and `HOME`** — the rule exists because
`headless_denies_missing_sandbox_and_records_the_reason` broke exactly this way
once before. It is evidently not applied to these two.

**Decision:** the in-process headless tests now serialize their temporary `HOME`
overrides and restore the previous environment afterward. Their config and
state are isolated per test, so they exercise the real config-loading path
without depending on the developer's `~/.pluto`.

## 6. Batching is poor and only visible after the run is over

80 tool calls across 60 model requests: **1.33 calls per request**.

`BudgetUsage::calls_per_model_request` exists for precisely this, and its doc
comment says a run at one call per request "serialized work that could have been
batched, and raising the limit would only buy more of the same". That describes
this run. But the ratio appears *only* in the budget-exhaustion message, so it
is unavailable while there is still time to act on it.

**Decision:** add concise batching guidance to the built-in agent system
prompt: independent tool calls should be issued together, while dependent
calls remain sequential. The event/budget surface remains unchanged; this is a
model-behavior affordance rather than a new heuristic or status-line policy.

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
