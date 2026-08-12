# Compact Activity Receipts

## Status

Implemented in the compact activity rail. The shipped design uses chronological coalescing, a pinned reasoning heading, bounded one-line rows, shell command summaries, and the full chronological activity transcript behind expansion.

## Summary

Compact activity uses progressive disclosure while retaining chronological receipts:

```text
╭─ Fixing the statusline gap · 55 tools
│ … +31 earlier calls
│ ✓ Explored 6 files · status.rs, view.rs, +4
│ ✓ Edited pluto-cli/src/ui/components/status.rs
│ ✓ Ran $ cargo test --workspace
│ ⠹ Ran $ cargo clippy -p pluto-cli
╰─
```

The full argv, output, and reasoning remain available through expansion.

- Compact activity becomes the default; verbose remains available for debugging.
- This follows Claude Code’s one-line [focus view](https://code.claude.com/docs/en/fullscreen), OpenCode’s [`/details` toggle](https://dev.opencode.ai/docs/tui/), and Gemini CLI’s [tool-specific compact rendering](https://github.com/google-gemini/gemini-cli/blob/main/packages/cli/src/ui/components/messages/ToolGroupMessage.tsx).
- Do not generate new summaries with an LLM. Derive receipts deterministically from tool names, targets, outcomes, and mutation reports.

## Implementation Changes

- Add `ActivityDetail::{Compact, Verbose}` and persist `[ui] activity_detail = "compact" | "verbose"`; default to `compact`. Add `/activity compact|verbose`. Switching flushes the active segment, affects subsequent output, and does not rewrite native scrollback.
- Make activity detail independent from `UiLayout`: layout controls chrome/status/input presentation; activity detail controls reasoning and tool visibility. Explicit `verbose` shows full activity even with zen chrome.
- In compact mode, retain a private activity segment from the first reasoning/tool event until assistant-visible prose or turn completion. Pin the first complete, deterministically extracted reasoning sentence for the whole segment; use Working… until one exists. Tool state belongs in the last rail row, not the heading. The full reasoning remains private until expansion:
  - Before any complete reasoning sentence or tool starts, show a neutral `Working…` fallback.
  - Once a reasoning sentence is available, keep it as the stable heading. Present-tense tool phases such as `Running $ …`, `Reading …`, and `Editing …` appear only on the volatile row.
  - While tools run, keep a bounded rail of compact one-line call receipts visible. Older calls collapse to a count; the complete chronology remains available through expansion.
  - On a prose boundary, cement one receipt before the prose. On completion without prose, cement it before returning idle.
  - Keep successful edits as individual one-line path entries in the rail; promoted `ActivityEdit` receipts retain their diffstat detail. Approvals retain their exact existing modal; failures and cancellations retain visible status/output. These promoted events still contribute to receipt totals.
  - Parallel and sequential calls share the same segment; do not limit aggregation to one `ToolBatch`.
- Add expandable activity transcript content containing the segment’s reasoning and exact chronological calls/results. Integrate receipts into existing Ctrl+O and `/expand [n]` ordering; expansion appends full details without mutating prior scrollback.
- Derive summaries with existing tool presentation metadata:
  - Reads/searches/listings report counts and bounded target summaries.
  - Shell calls use a deterministic one-line summary: repeated `cd … &&` preambles and pipeline tails are removed, long quoted bodies become `…`, and the row is elided middle-out. The complete command remains available through expansion.
  - Consecutive successful exploration calls coalesce chronologically; homogeneous runs use their specific verb, mixed runs use `Explored`, mutations and shell calls stay individual, and opaque calls fold only with adjacent calls of the same name.
  - Mutation rail rows report paths; promoted `ActivityEdit` rows include the mutation report path and diffstat.
  - Unknown/MCP tools report `used <tool> × N` without guessing semantics.
  - Receipt markers are `✓`, `✗`, `⊘`, or neutral `•` for legacy outcomes that cannot be established.
- Preserve tool outcomes across resume by adding optional tool-status metadata to stored tool messages and a forward-only SQLite schema migration. Existing rows read as unknown rather than being falsely presented as successful; provider request encoding ignores this UI/audit metadata.
- Rebuild compact segments during history restoration using user messages and assistant-visible prose as boundaries. Never restart provider or tool work during restoration.

## Public Interfaces

- New `ActivityDetail` UI enum with `compact` and `verbose` labels.
- New `[ui].activity_detail` configuration field, defaulting to `compact`.
- New `/activity compact|verbose` command.
- Existing `/expand` and Ctrl+O additionally expand activity receipts.
- Stored tool messages gain optional outcome metadata; old databases remain readable through the migration.

## Test Plan

- Add named reducer regression scenarios for long mixed sequential barrages, parallel batches, reasoning-only waits, prose boundaries, promoted edits, failures, approvals, cancellation, and unknown tools.
- Add compact/verbose and transcript/zen goldens at narrow and normal widths, including bounded one-line rail rows, shell elision, promoted mutation diffstats, expansion order, and restored legacy neutral outcomes.
- Add storage migration and round-trip tests proving tool outcomes persist while provider wire payloads remain unchanged.
- Add a second-process tmux resume scenario using the same isolated home: assert compact restoration, promoted events, no implicit tool/provider restart, Ctrl+O expansion, and successful reuse with a new prompt.
- Update profiling/benchmark workloads for a long mixed-tool segment, compact live updates, receipt cementing, expansion, and verbose compatibility; verify repaint volume decreases in compact mode.
- Run the required gates:
  - `cargo test -p pluto-cli`
  - `cargo test -p pluto-tui --all-features --all-targets`
  - Relevant tmux integration tests
  - Both all-target checks
  - Clippy with `-D warnings`
  - `cargo fmt --check`
  - Framework coupling boundary search

## Assumptions

- Compact mode is the new product default; verbose is an explicit diagnostic preference.
- No HTML prototype precedes implementation.
- Reasoning remains durable and expandable; compact scrollback may retain only its short extracted progress heading.
- Activity summaries are presentation state; complete engine history remains authoritative.
