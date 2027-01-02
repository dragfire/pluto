# Recoverable context, on-demand MCP tools, and a quieter read ledger

## Status

**Slices 1 to 3 are done. Slice 4 is not started.** Each slice is one reviewable
change. Slice 4 depends on part of
[`CONTEXT_COMPACTION_LONG_TASK_PLAN.md`](CONTEXT_COMPACTION_LONG_TASK_PLAN.md).

| Slice | Change | Why in this order |
| --- | --- | --- |
| 1 | Only whole-file overwrites depend on the read ledger | Smallest, and felt in every session |
| 2 | Cleared tool results can be fetched back | Removes repeated calls, above all MCP calls |
| 3 | MCP tool definitions are loaded on demand | Frees the fixed part of each request |
| 4 | Summaries are prepared in the background | Largest; needs the projection guard first |

## Slice 1: read ledger

### What happens today

The ledger holds one record per path: `digest` (the revision) and `visible`
(whether the model was shown the whole file). `edit_file`, `write_file`, and the
"unchanged" answer of `read_file` all depend on it.

| Situation | Result today |
| --- | --- |
| `search_files`, then a ranged read, then an edit | Refused as "not read", although the tool descriptions recommend that order |
| The file was read with `cat`, then an edit | Refused as "not read" |
| The same edit sent again | Accepted: the refusal itself records the digest |
| A trim or summary removed an old read | The record goes, so the next edit is refused |
| A session is resumed | The ledger starts empty, so the first edit of each file is refused |
| `cargo fmt` or another command rewrote the file | Refused as stale, even if the anchor still matches exactly once |
| The model asks again for a file it has read | Gets "unchanged" until it passes `force: true` |

For an unread file the check protects nothing: it costs one request. What
protects the file is matching. `old_text` must occur exactly once in the current
bytes, and the edit is applied to those bytes.

### Change

The ledger keeps one fact per path: the digest of the file when this session last
knew its contents. Only an overwrite by `write_file` is refused because of it.

1. `edit_file` never refuses because of the ledger. Matching decides, for
   `replace_all` too. `expected_sha256`, when given, MUST still match.
2. If the file changed since the session last knew it, a successful edit says so.
3. `read_file` always returns content. The "unchanged" answer goes, and with it
   `visible`, `ReadEvidence`, and the advice to pass `force: true`. A `force`
   argument is still accepted and has no effect, because a resumed session or a
   model's habit can send it. The schema does not show it.
4. An edit or an append MUST NOT make an overwrite possible that was not possible
   before. It moves the record forward only if the record matched the bytes it
   started from. Otherwise it leaves the record as it is.
5. An overwrite stays as strict as today. Clearing an old result still removes
   the record of its paths.

The ledger guards against mistakes. It is not a security boundary: `bash` can
write any file it can reach, and Pluto cannot know what a shell command showed.

### Failure modes

- The file changed near the anchor and the edit no longer makes sense there. The
  note and the diff show it. This is the price of point 1.
- Another process writes between the read and the rename. The digest check at
  the staging step stays as it is.
- A repeated read puts the file in the history twice. Its size limit and the trim
  bound that.

### Tests

- Search, ranged read, edit: no refusal. The same after a trim.
- A file changed outside Pluto: a unique anchor applies with the note; an
  ambiguous or missing one is refused.
- Unread file, edit, then overwrite: the overwrite is refused.
- Read, edit, then overwrite: accepted. Read, trim, overwrite: refused.
- Run `tests/evals/edit_file/bench.sh` before and after. It sends paid requests
  to a provider, so it needs the user's approval.

## Slice 2: fetch cleared results

### What happens today

A cleared result becomes `[N bytes of <tool> output elided ... Re-run the call if
you still need it.]`. Repeating an MCP call can repeat its effect. The original
stays in the session database, as the model saw it.

### Change

1. A cleared result names a reference: `[N bytes of mcp__docs__search output
   cleared. Call recall_result with ref "r1842" to see it again.]`
2. A new built-in tool `recall_result { ref, offset? }` returns the stored text,
   in pages that respect `max_output_bytes`.
3. A summary gets a list of references for the results it covers: reference,
   tool, and a short form of the arguments. Pluto writes the list, not the
   model. It has a fixed size limit and keeps the newest entries.
4. If the agent does not have `recall_result`, the note gives no reference. For
   an MCP or `bash` call it MUST NOT advise to repeat the call.

### Boundary

- The reference is the row id of the result. Provider call ids are not unique
  within a session and not every model sees them.
- The history store gets one method: load one tool result by session and id.
  `flatten` discards ids today, so the trim has to receive them beside the
  messages. This is the main work of the slice.
- The tool reads only its own session. A child cannot read its parent's results.
- No approval is needed: the model has already been given this text.
- Text from MCP stays inside `<untrusted_external_content>`, as it was stored.
- Recalled file content is old. The result says so, and the read ledger MUST NOT
  record it.
- When a recalled result is itself cleared, its note names the original.

### Failure modes

Unknown reference, reference of another session, and a row that is not a tool
result are typed errors with one text for the model: no such result in this
session.

### Tests

- Trim an MCP result, recall it, and compare it with the original. The server
  fixture MUST have received one call.
- The same after a summary and after a resume.
- The prefix stays byte-identical between two requests without a new trim step.

## Slice 3: MCP tools on demand

### What happens today

Every registered definition is in every request. Together they may take a quarter
of the window. What does not fit is left out.

### Change

```text
session start: list tools ─> total small? ── yes ─> definitions in `tools` (today)
                                  │
                                  no
                                  ▼
             system message: server and tool names only
             tools: find_mcp_tools, call_mcp_tool      (fixed for the session)

model ─> find_mcp_tools("create issue") ─> definitions as a tool result
model ─> call_mcp_tool(name, arguments)  ─> handled as mcp__server__tool
```

- The definitions arrive as tool results at the end of the history. `tools` and
  the system message do not change, so the cached prefix stays.
- Adding a definition to `tools` when it is first used is rejected: it would
  lose the whole cache each time.
- The tool search of a provider is not used. Pluto speaks the chat completions
  format to many providers.
- The decision is made once, when the session starts.

### Boundary

- `call_mcp_tool` is turned into the real tool **once, where the model's calls
  arrive**. Tool filters, approval, events, history display, and the ACP request
  see `mcp__server__tool` and its arguments. A second path to an MCP tool that
  skips one of these is the main risk of this slice.
- An agent finds and calls only tools that its `ToolFilter` admits.
- The system message holds names only. Descriptions are text from the server and
  come inside `<untrusted_external_content>`.
- Arguments MUST be an object with the top-level fields that the schema requires,
  checked before the user is asked. An error returns the schema. The server checks
  the rest.
- Setting: `[mcp].tool_loading = "auto" | "direct" | "on_demand"`. An unknown
  value is a typed error. `auto` switches above 10% of the window; the number is
  a starting point to be measured.
- In `on_demand`, tools that do not fit today become reachable.

### Failure modes

- Smaller models may handle the extra step badly. `direct` keeps today's
  behavior, and `auto` leaves small setups alone.
- After a definition has been cleared, the model can search again.

### Tests

- A denied, filtered, or unknown tool behaves the same through `call_mcp_tool`
  and directly.
- `tools` is byte-identical before and after a search and a call.
- A cache test with an MCP server, which is missing today for `direct` too.

## Slice 4: summaries in the background

### What happens today

At 70% of the history budget, Pluto summarizes and the next request waits. The
compaction plan deferred background work (its section 9) because summaries of
abandoned tasks are wasted spend. That concern stands, so this slice limits it.

### Before this slice

From the compaction plan: the projection guard (slice 3, item 2) and the overall
deadline (slice 3, item 4). Without them, the background would start summaries
that reclaim too little or never end.

### Change

```text
55% ─> start one summary of a fixed older part, beside the turn
       the conversation goes on; new messages are not in that part
70% ─> summary ready?    use it, no wait
       still running?    wait for it, as today
       failed?           trim, as today
```

- A checkpoint already has a fixed end (`covers_through_id`), so messages that
  arrive meanwhile stay as they are.
- The finished summary is kept in memory until 70%. Saving it earlier would put
  it in the next request and lose the cache too soon.
- Results are removed from the read ledger when the summary is used, not when it
  is made.
- At most one background summary runs per session. It starts only while a turn is
  active, never while idle.

### Boundary

- `AgentRunner` owns the task. `Esc`, the end of the session, a budget stop, and
  a switch of agent or model cancel it. `Esc` MUST stop all model spending.
- Its tokens are reserved and counted like those of a summary today.
- Child agents and `pluto run` follow the same rules.

### Failure modes

- The turn ends between 55% and 70%: the summary stays for the next turn. If the
  session ends, its cost is wasted. This is at most one summary.
- Two requests at once can hit a provider's rate limit. A background failure
  counts once for the existing back-off and shows no error.

### Tests

- A held summary does not delay the next request.
- Messages that arrive while it runs are in the request word for word.
- `Esc` while it runs: no further request, and no checkpoint is saved.

## Gates

Those of `AGENTS.md` and `pluto-cli/AGENTS.md`, per slice. Each new test MUST be
seen to fail against the defect it names.

## Not included

- Hand-off to a new session, and compaction by the provider.
- `cache_control` markers, which the compaction plan defers.
- Changing the store so that the ledger survives a resume. Slice 1 makes it
  unnecessary for edits.
