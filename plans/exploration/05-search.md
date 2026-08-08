# 05 — Search

**Source doc:** §14–17, §45, §46, §42 Phase 3 · **Depends on:** 04 · **Deliverable:**
`search(query, scope?) -> Vec<SearchResult>`

Two ideas carry this document, and neither is embeddings:

1. **Search is a router, not a fan-out** (§14). Every call picks the cheapest strategy likely to
   work. It does not run every retrieval system and merge.
2. **Progressive widening** (§15). Search the smallest useful scope first and widen only on weak
   results. §15 calls this *"the key scaling behavior"* — it is what makes a 2M-file monorepo cost
   the same as a small one for a well-scoped question.

No embeddings, no LLM classifier. §19: *"For V0, build no classifier LLM."*

---

## Design

### Routing

```rust
pub enum SearchIntent { Path, Symbol, Lexical, Conceptual }

pub fn classify(query: &str) -> SearchIntent {
    if looks_like_path_or_glob(query) { return SearchIntent::Path; }      // has / or * or a known ext
    if looks_like_identifier(query)   { return SearchIntent::Symbol; }    // single token, ident chars
    if looks_like_exact_literal(query){ return SearchIntent::Lexical; }   // SCREAMING_CASE, quoted, has _ or ::
    SearchIntent::Conceptual                                             // multi-word natural language
}
```

Pure, total, and exhaustively table-tested — it is the highest-leverage 20 lines in the engine, and
free to get right. Seed the table from real queries: `RefundProcessor`, `*.proto`,
`RETRY_MAX_ATTEMPTS`, `where failed refunds get retried`, `pluto-engine/src/agent.rs`, `impl Tool for`,
`tool registry`.

The intent is **advisory**. A `Symbol` search that finds nothing falls through to `Lexical` before
widening scope — cheaper than re-searching the world, and it covers the common case of a
misremembered identifier.

### Scope ladder (§15)

```
1. current working set        files already in this task's session
2. current packages           packages containing those files
3. dependency neighborhood    those packages' deps and reverse-deps (02's `dependents_of`)
4. global package catalog     all packages, by name/description/path
5. repo-wide exact search     the honest fallback
```

```rust
pub struct Scope { paths: Vec<RepoPath>, packages: Vec<PackageId>, rung: Rung }

fn is_good_enough(results: &[SearchResult], intent: SearchIntent) -> bool
```

`is_good_enough` decides when to stop climbing. Keep it conservative and explicit: at least one
result above a score floor, and for `Symbol` intent, at least one *definition* rather than only
mentions. Tune against 01's task suite — this threshold is the single biggest lever on the
irrelevant-bytes metric, so it gets its own sensitivity analysis in 09.

An explicit `scope` argument from the caller pins the ladder to that rung and disables widening. §15
requires the caller be able to override; automatic widening is the *default*, not the only mode.

### Strategies

**Path** — match against the file list `Repo` already holds; no content read at all.

**Symbol** — the payoff of 04. Look up definitions by symbol key and by name across artifacts in
scope. Requires a name→(blob, symbol) map, which is the one place this design keeps an index. Keep it
**scope-local and in-memory**, built by analyzing files in the current rung, never global. This is
the boundary that must not be crossed: a global symbol index is exactly the "global precomputed
symbol relationship database" §4 forbids.

**Lexical** — regex/literal over files in scope. `pluto-engine/src/tools/search.rs` already does this
well: sorted `ignore::WalkBuilder` walk, streamed line reads, binary detection by UTF-8 failure,
size-capped. **Do not refactor `search_files` to share code with this.** It is well-tested, agent-facing,
and its output contract is text; ours is structured. Duplication of ~80 lines of walk logic is the
cheaper trade. Do share the *conventions*: `sort_by_file_path(Path::cmp)`, `max_file_bytes` skip,
abandon-on-first-non-UTF-8.

**Conceptual** — with no embeddings, this is: tokenize the query, drop stopwords, expand a small
hand-written synonym table (`retry`→`attempt|backoff`, `delete`→`remove|drop`), then run lexical and
package-metadata matching over the expansion and rank by term coverage. Deliberately modest. §18's
semantic layer is document 10, and it is only built if 09 shows routing is what's failing.

### Ranking (§16)

```rust
pub struct Evidence { lexical: f32, symbol: f32, structural: f32, package: f32, semantic: f32 }
```

Weights per intent, from §16 (symbol-heavy for identifiers, semantic-heavy for natural language,
balanced otherwise). §16 itself says *"the exact weights are not important initially"* — so they live
in one `const` table with a comment saying so, and 09 tunes them.

### Results explain themselves (§17)

This is a feature, not polish. The agent's next move depends on *why* something ranked, and a bare
score gives it nothing to reason with.

```rust
pub struct SearchResult {
    pub entity: EntityRef,
    pub score: f32,
    pub evidence: Evidence,
    pub reason: String,        // "exact match on `RefundProcessor`; defined in //payments/refunds"
    pub preview: Option<String>,
}
```

`reason` is generated from whichever evidence components are non-zero, in a fixed order, template-
based — no LLM. Rendered as §17's shape:

```
1. ExecutionContext::resolve_existing
   pluto-engine/src/tools/context.rs:106

   Why:
   - exact match: resolve_existing
   - definition in package pluto-engine
   - referenced by 4 files in scope
```

### Entity references (§6)

```rust
pub enum EntityRef {
    File   { path: RepoPath, blob: BlobId },
    Symbol { path: RepoPath, blob: BlobId, key: SymbolKey },
    Package{ id: PackageId },
}
```

Carrying `blob` is what makes a reference verifiable: `inspect` on a stale ref detects the mismatch
and re-resolves rather than reporting positions from a version of the file that no longer exists.
**Line numbers are never identity** (§6) — they appear in rendered output only.

### Caching (§33 L3)

Search results cache under `(query, scope, rung, head_commit, dirty_set_hash)`. Revision-scoped, not
content-addressed, so it is invalidated wholesale by any change to the dirty set. Small and in-memory;
this is a within-task optimization, not a persistence concern.

### Budgets

Every search reports what it cost — files walked, files parsed, rungs climbed — and stops at the
session budget (07). A budget-stopped search returns partial results with `budget_exhausted: true`,
never an error (§22).

---

## Files

**Added:** `pluto-explore/src/search/mod.rs` (entry point, ladder driver), `router.rs` (`classify`),
`lexical.rs`, `symbols.rs` (scope-local symbol map), `paths.rs`, `conceptual.rs`, `rank.rs`,
`reason.rs`, `scope.rs`.

**Modified:** `pluto-explore/src/lib.rs` re-exports `SearchResult`, `EntityRef`, `Scope`.

## Verification

1. **`classify` table test** — ~40 (query, expected intent) pairs including every example from §14
   and §46, plus adversarial ones: empty string, one character, a whole sentence containing an
   identifier, a path that is also an identifier.
2. **Ladder behavior** — fixture repo with a symbol in a far-away package. Assert: a search from a
   working set in an adjacent package climbs exactly as many rungs as needed and no more, and the
   `rungs_climbed` counter proves it. Assert an explicit `scope` disables widening entirely.
3. **Strategy correctness** — for each intent, a fixture where the right strategy finds the answer
   and the wrong one does not; assert the router picks the right one.
4. **Ranking stability** — golden-file the ranked output for 10 fixture queries. Weight changes then
   show as reviewable diffs rather than silent behavior drift.
5. **Reason strings** — every result has a non-empty `reason` naming at least one real evidence
   component; no result claims evidence it scored zero on.
6. **Output contract** — assert the CROSS-CUTTING §1 rules hold: summary footer always present,
   truncation at the end with a resume cursor, deterministic order. Mirror
   `truncation_keeps_a_prefix_and_a_cursor_that_resumes_it` (`search.rs:394`).
7. **Dogfood** — run 01's 20 retrieval questions through `search()` directly, no agent. Report
   precision@3 against the ground truth. This is the cheapest early signal on whether 09 will pass,
   and it costs no LLM calls.
8. **Performance** — narrow-scope search < 200 ms; record the rung distribution over the task suite.

## Out of scope

No embeddings (10), no LLM planner (10), no reference resolution (06), no persistence of the symbol
map — it is rebuilt per scope, per session, on purpose.
