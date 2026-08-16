# Deterministic contention coverage for the filesystem tools

## Status

Open follow-up. The ordering defect described below is **fixed**; what is
missing is a test that would catch its return. Everything else from the
`edit_file` reliability work has landed.

## What is already guaranteed

`edit_file` and `write_file` both hold a per-path `mutation_lock` across the
whole read-modify-write, and both consult *and* refresh the session read ledger
**inside** that lock:

- `edit_file` reads the ledger at `tools/fs/edit/mod.rs` after hashing the file
  and refreshes it before the guard drops.
- `write_file` refreshes at `tools/fs/write.rs`, before `Ok(report)` — the guard
  is still held.

That placement is the fix. Refreshing after the worker returns leaves a window
where the file holds new bytes but the ledger holds the old digest, and a
concurrent `edit_file` reading in that gap is rejected as stale against a change
the sibling call had already completed.

## What is not tested

Existing coverage is `edit`/`edit` and `write`/`write`
(`tools/fs/mod.rs::concurrent_edits_to_one_path_do_not_lose_an_update`,
`concurrent_mutations_with_one_digest_cannot_both_succeed`). Both repeat a
`tokio::join!` a fixed number of times and rely on the scheduler to interleave
them. That is real coverage of lost updates, but it is probabilistic: an
implementation that happened to serialize would pass.

There is **no** `write`→`edit` contention test at all, which is precisely the
pair the ordering defect above lived in.

## What the test needs

Injected synchronization points, not sleeps or repetition, around:

```
read file  →  check ledger  →  persist replacement  →  refresh ledger  →  release lock
```

so a schedule such as "write persists, edit acquires the lock, write refreshes
the ledger" can be forced rather than hoped for.

The accepted outcome must be stated explicitly: either a valid serialized
success, or a *classified* conflict. A spurious `NeverRead` or `Stale`
rejection after an in-process write that already completed is a failure, not an
acceptable interleaving.

## Why it was deferred

The seams have to live in production code. `AGENTS.md` requires profilers and
tests to drive the same public paths production uses rather than test-only
helpers, so adding barrier hooks to `edit_file`/`write_file` needs a design that
does not become a second execution path. Options worth weighing when this is
picked up:

1. A `#[cfg(test)]` hook trait on the mutation path — smallest change, but the
   thing under test is then not quite the thing that ships.
2. Making the lock acquisition and ledger access injectable through the existing
   `ExecutionContext`, which production already threads — larger, but the tested
   path stays the production path.
3. `loom`, which explores interleavings without bespoke seams, at the cost of
   modelling the filesystem work it cannot execute.

Option 2 is the one that fits the repo's stated rule.
