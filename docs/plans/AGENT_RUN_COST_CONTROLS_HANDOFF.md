# Agent Run Cost Controls — Handoff

## Status
Not started. Investigation and design only; no code has been written for any
item below. This file describes future work — it does not belong in
`docs/plans/done/` until something ships.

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

### 2. Tool-contract taxes (10 of 15 failures)
- **Read ledger.** Any plan-driven session starts with an empty ledger while the
  plan names a dozen paths, so the first edit to each is guaranteed to fail.
  Options: prewarm the ledger from paths in the initial prompt; have
  `edit_file` read the file itself instead of bouncing the call; or persist the
  ledger across sessions keyed by digest. Each has a different safety story —
  the guard exists because stale anchors are dangerous, and weakening it
  silently is worse than the tax.
- **Digest UX.** Stop requiring a model to transcribe 64 hex characters. A short
  prefix, an opaque token, or a server-side digest. Separately and regardless:
  distinguish a malformed digest from a genuine conflict in the error message.

**Open:** whether the read guard can be satisfied without a full re-read.

### 3. Stall detection
The structural fix, and the one with real design questions. Halt or warn on
observable no-progress rather than on a token total — a flat cap is equally
blind, just cheaper.

Candidate signals, all already in the store: N consecutive `tool_status = 'err'`;
the same tool + args hash repeated; the same path failing twice; edits
accumulating with no test command run.

Against the incident: three back-to-back pairs of read-guard failures and two
same-path digest retries. A threshold as crude as "3 consecutive tool errors"
trips on all of them.

**Open, and genuinely hard:**
- What counts as progress? A long legitimate tool sequence must not trip it.
- Hard halt, or a prompt injected into the agent's context?
- Where does this live — engine (`AgentRunner`), or CLI? It must not become a
  render-policy concern.
- What is the failure mode when the detector itself is wrong? A false halt in
  the middle of correct work is a real cost too.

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

**Open:** threshold value, whether it is a hard trigger or a prompt, and whether
compaction can lose the read-ledger state item 2 depends on.

## Framing for whoever picks this up

Items 1 and 2 reduce the *rate* of waste. Items 3 and 4 cap its *duration*.
They are complementary and 1 is a config line, so start there.

Do not implement a bare token ceiling and call this done. It would have
truncated the incident run at an arbitrary point with no diagnosis, and it fires
identically on a run that is making perfect progress.

## Related

`docs/plans/SESSION_DIFF_PLAN.md` is the plan the incident run was implementing;
it is a good specimen of the plan-doc-drives-fresh-session pattern that causes
the read-ledger tax in item 2.
