# 08 — Agent Integration

**Source doc:** §5, §40, §42 Phase 7 · **Depends on:** 07 · **Deliverable:** explore tools the model
can actually call

Everything so far is invisible to the model. This document exposes it — and it is the phase most
likely to fail for non-technical reasons, because a well-built tool with a badly written description
gets ignored or misused.

---

## The tools

Five, matching §5's API, in `pluto-engine/src/tools/explore/`:

| Tool | Purpose |
|---|---|
| `explore_search` | discovery — conceptual, symbol, path, or literal |
| `explore_inspect` | structure of an entity without reading it |
| `explore_references` | inbound usage, confidence-ranked |
| `explore_neighbors` | bounded local graph expansion |
| `explore_read` | source for one entity, not the whole file |

Prefixed names, deliberately. The model already has `search_files` and `read_file`; `search` and
`read` alongside them would be a coin flip on every call. The prefix also makes 01's per-tool metrics
unambiguous.

**`glob`, `search_files`, and `read_file` stay first-class** (§5, §40). §40 is explicit: *"The goal
is not to replace grep. The goal is to stop using blind repo-wide grep as the only discovery
mechanism."* Removing them would be measured as a regression by 01, correctly.

### Implementation shape

Each follows the existing tool pattern exactly (`tools/search.rs` is the reference):

```rust
#[derive(Deserialize, JsonSchema)]
struct ExploreSearchArgs {
    /// What to look for: an identifier, a path or glob, an exact literal, or a
    /// description in plain language.
    query: String,
    /// Restrict to these packages or paths. Omit to let the search widen
    /// automatically from what this task has already looked at.
    scope: Option<ScopeArg>,
    limit: Option<u32>,
}
```

- `schema()` is `serde_json::to_value(schemars::schema_for!(...))`, as every tool does.
- Doc comments on arg fields **are** the model's parameter documentation — `search.rs:28-49` shows
  the standard, including when *not* to use a parameter.
- Work goes through `spawn_blocking` where CPU-bound (`search.rs:82`).
- Output honours CROSS-CUTTING §1: summary footer always, truncate at end, resume cursor.
- `ctx.explore` is `None` → a clear error naming the config key that enables it.

### Registration

Add to the `all_tools` vec in `pluto-engine/src/tools/mod.rs:73`. Gating already exists: a tool only
registers every compiled-in tool; each agent's `ToolFilter` controls access.

**They are absent from the default `enabled` list until 09 passes.** That is the dark-launch
mechanism, and it costs nothing to build because it already exists. `headless.rs` hardcodes its own
six-name list (`:184-196`) — 01 replaced that with `--tools`, which is what lets the benchmark run
both variants.

### TUI rendering

A new tool renders as an opaque 3-line `name({json})` blob unless it gets entries in
`pluto-cli/src/ui/toolview.rs`:

- `group_verb` (`:71`) — `explore_search` → "Exploring/Explored/searches",
  `explore_inspect` → "Inspecting/Inspected/entities". `None` means never collapse, which is wrong
  for these; they will be called in batches.
- `call_target`'s `STRUCTURED` list (`:278`) — so the headline shows the query or entity rather than
  a JSON blob. The existing serde-alias trick handles the differing field names.
- `DIFF_TOOLS` (`:31`) does not apply; these produce no mutations.

Then `pluto-cli/src/ui/components/transcript.rs` picks them up automatically via `render_tool`
(`:262`) and the collapsed-group renderers.

`explore_search` results are the one case worth a custom body renderer: §17's numbered
result-plus-reason format is much more readable than three lines of raw output, and the user watching
the agent work is a real audience for *why* it looked where it did.

---

## Prompt guidance

Two layers, and using the wrong one is a real cost.

### Per-tool: `Tool::description()`

The primary channel. Existing descriptions already steer — `search.rs:66` says *"Prefer this over
running grep through bash"* and `read_file`'s warns against paginating a file readable in one call.
Same voice, and each description says what the tool is **for** and when **not** to use it:

> `explore_references` — Finds where a symbol is actually used, filtered by AST so matches in
> comments, strings, and unrelated identifiers are dropped. Scoped by visibility: a `pub(crate)`
> symbol is searched only within its crate. Each result carries a confidence — follow high-confidence
> results directly; verify low-confidence ones with `search_files` before relying on them. Reports
> what it did not search when it hits its budget.

That last sentence is load-bearing. §25's whole payoff is behavioral, and the model only acts on
confidence if told how.

### Global: `system_message`

`pluto-engine/src/agent.rs:1368-1381` wraps every agent's prompt with the workspace root, the
relative-path rule, and an existing tool-usage directive about concurrent calls. It is rebuilt every
turn and inserted at history index 0.

Add §42 Phase 7's ordering, compressed:

```
Prefer explore_search over repo-wide search_files for discovery. Use
explore_inspect to understand a candidate before reading it. Use
explore_references before changing a public symbol. Use search_files for exact
textual verification, and read source before modifying it.
```

Four sentences, not twelve. Every token here is paid on every turn of every conversation, and long
tool preambles are the classic way to make a model worse at everything else.

**There is a test pinning this text at `agent.rs:1417`** — update it deliberately, as the record of
an intentional change.

**Do not put the working memory map in the system message.** §26's map is per-task and changes every
turn; the system message sits at index 0 of a history windowed for a stable prefix
(`agent.rs:1291`, `:1519`) to keep provider prompt caching effective. Mutating it per turn would
invalidate that cache on every request. The map is returned in tool output instead — see 07.

---

## Rollout

| Stage | Gate |
|---|---|
| 1. Dark | Registered but absent from default `enabled`. Only 01's benchmark turns them on. |
| 2. Opt-in | Documented in `config.toml`; `[explore] enabled = true` for anyone who wants it. |
| 3. Default | Only after 09 passes. Existing tools remain registered. |

`edit_file`/`write_file` call `Repo::mark_dirty` so §30's lazy-reparse works — the runtime already
knows exactly which path became dirty, which is cheaper and more reliable than re-stating the tree.
Wire it through `ctx.explore`, skip silently when that is `None`.

---

## Files

**Added:** `pluto-engine/src/tools/explore/mod.rs` plus `search.rs`, `inspect.rs`, `references.rs`,
`neighbors.rs`, `read.rs`.

**Modified:** `pluto-engine/src/tools/mod.rs` (register in `all_tools`);
`pluto-engine/src/agent.rs` (`system_message` + its pinning test at `:1417`);
`pluto-cli/src/ui/toolview.rs` (`group_verb`, `call_target`, optional result renderer);
`pluto-engine/src/config.rs` (`[explore]` section);
`pluto-engine/src/tools/fs/mod.rs` (`mark_dirty` on mutation);
`config.toml` + `docs/` for the new configuration.

## Verification

1. **Schema sanity.** Every tool's `schema()` is valid JSON Schema with a description on every field;
   assert no field is undocumented — the model cannot use what isn't described.
2. **Registration gating.** `build_registry` with and without the explore names; assert exact
   registry contents, extending the existing test at `tools/mod.rs:102`.
3. **Disabled path.** `ExecutionContext` without an explore handle → each tool returns a clear,
   actionable error naming the config key; no panic.
4. **Output contract.** Per tool: summary footer present on empty results, truncation at the end with
   a working resume cursor, output never exceeding `max_output_bytes`.
5. **TUI rendering.** `insta` snapshots of a transcript containing each explore tool, collapsed and
   expanded, at widths 20/40/80 — matching the existing parameterization in `ui/view.rs:1352-1577`.
6. **System prompt.** Update the `agent.rs:1417` assertion; separately assert the added guidance is
   under a token budget, so it cannot grow unnoticed.
7. **Dirty marking.** Edit a file via `edit_file`, then `explore_inspect` a symbol in it; assert the
   new content is reflected and that three consecutive edits cause exactly one reparse (§30).
8. **End-to-end, no network.** wiremock-driven agent run that calls `explore_search` then
   `explore_inspect`, asserting both results reach history correctly — the `agent_fsm_test.rs`
   `run_loop_integration` pattern.
9. **Live smoke.** One real task in the TUI. Confirm the model actually calls the explore tools,
   renders legibly, and that `explore_search` results are readable in context.

## Out of scope

No default-on (09 decides), no removal of any existing tool, no semantic routing.
