# Replay corpus

`sessions.json` is the *shape* of 34 real Pluto sessions — 1,444 messages — with
none of their content. It exists so changes to history trimming and the read
ledger can be measured against real usage without a provider, a token, or a
session database on the machine running the test.

## Measuring

```sh
cargo test -p pluto-engine --lib replay -- --ignored --nocapture
```

`PLUTO_REPLAY_BUDGET=<bytes>` sweeps the history budget; the default is
`DEFAULT_MAX_HISTORY_BYTES`. The budget matters — both algorithms trim *to* the
budget, so most of what changes is visible in messages retained rather than
bytes sent.

## What is in it

Per message: role, content byte length, reasoning byte length, `tool_call_id`,
and the tool calls it issued (id, tool name, argument byte length, and for
`read_file` a per-session path pseudonym plus whether the read was ranged). Tool
results additionally carry an 8-character SHA-256 prefix of their content, which
is what makes "these two reads returned the same bytes" answerable.

## What is not in it

No file contents, no source, no transcripts, no prompts, no home paths, no real
session ids, no real file paths. Content is reconstructed as filler of the
recorded length, which is all `message_bytes` — and therefore every number the
harness reports — actually depends on.

Verified against the real database it was derived from: at a 256 KB budget the
corpus reproduces request bytes to within 0.01%, and messages-lost and
reasoning-retained exactly.

## Regenerating

Rarely, and only when these sessions stop representing how the agent is used:

```sh
PLUTO_REPLAY_DB=~/.pluto/pluto.db \
  cargo test -p pluto-engine --lib export_replay_corpus -- --ignored --nocapture
```

Re-read the anonymisation in `src/agent_replay.rs` before committing a new one,
and check the result for paths and identifiers rather than assuming.

## Reading the numbers honestly

These sessions were recorded under the *old* algorithm, so their re-reads are
already baked into the history. A session run under the current one diverges,
and mostly toward doing less work. Treat the trim figures as a floor and the
ledger figure as an upper bound — the corpus cannot show a counterfactual.
