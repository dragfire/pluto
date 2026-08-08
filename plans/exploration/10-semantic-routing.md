# 10 — Semantic Package Routing (conditional)

**Source doc:** §18, §19, §38, §42 Phase 9 · **Depends on:** 09 · **Status: DO NOT BUILD** until 09's
diagnosis names *routing* as the failure mode

## Entry gate

Build this only if 09's traces show the specific pattern: **`explore_search` never surfaces the right
file at any rung** for natural-language queries, while symbol and literal queries do fine. That is
routing failure.

If instead the right file is surfaced and the agent reads something else, this document is the wrong
fix — that is ranking and presentation, and it is fixed in 05/08 for a fraction of the cost.

§38 lists what a global RAG system costs: indexing enormous numbers of chunks, embedding constant
churn, keeping vectors synchronized, branch divergence, duplicate and generated code, and retrieving
code that is semantically similar but structurally irrelevant. None of that is worth paying
speculatively.

---

## Scope: routing, not retrieval

§18 is precise about the role:

> Find which subsystem, package, file, or important symbol is conceptually relevant.

**Do not embed every code chunk** (§18). Embed summaries:

| Embedded | Not embedded |
|---|---|
| package summaries | function bodies |
| README and docs | every file |
| public API descriptions | test files |
| important file summaries | generated code |
| major public symbols | vendored dependencies |

Once the right subsystem is found, control returns to 05's structural and lexical retrieval. Semantic
search is rung 3.5 of the ladder, never the whole ladder — and it never returns a final answer, only
a scope.

The count matters: pluto has 3 packages and a few hundred meaningful public symbols. That is hundreds
of embeddings, not hundreds of thousands. The economics only work at this granularity.

---

## Design

### Summaries

```rust
pub struct Summary {
    pub entity: EntityRef,
    pub source_hash: BlobId,     // inputs' hash — regenerate only when inputs change
    pub text: String,
    pub embedding: Option<Vec<f32>>,
    pub generated_by: SummarySource,   // Derived | Llm { model, version }
}
```

Generated from what §18 lists: README, manifest, top-level filenames, exports, major symbols,
dependency list. For a package, that is mostly mechanical:

```
pluto-engine

Agent finite-state machine, LLM provider adapters, tool registry and
implementations, TOML configuration, SQLite history store.

Depends on: pluto-explore
Primary entry points: AgentRunner::run_loop, ToolRegistry::execute_call,
  LlmProvider::stream
```

**Start with derived summaries, not LLM-generated ones.** For a Cargo package, the manifest
description, README first paragraph, module names, and `pub` item names produce something close to
the above with zero cost, zero nondeterminism, and no cache-invalidation problem. Measure that first.
Only if derived summaries route measurably worse than LLM ones is the LLM step worth its cost — and
that is an A/B run, not an assumption.

`source_hash` covers all inputs, so a summary regenerates exactly when its inputs change. This is 03's
content-addressing applied one level up.

### Embeddings

- **Storage:** a `summaries` table in the existing artifact DB (§34's optional schema), embeddings as
  `BLOB`. At this cardinality a linear scan over a few hundred vectors is sub-millisecond — **no
  vector database, no ANN index.** Adding one here would be pure ceremony.
- **Provider:** reuse the configured provider's embedding endpoint where available; the
  `LlmProviderRegistry` (`pluto-engine/src/providers/mod.rs`) is the seam. A local model is the
  fallback for offline use.
- **Model identity in the key.** Vectors from different embedding models are not comparable; the
  model id and version participate in the cache key exactly as `analyzer_version` does in 03.
- **Failure is non-fatal.** No embedding provider configured, offline, or rate-limited → semantic
  routing silently disables and the ladder works as it does today. This must never be a hard
  dependency.

### Integration

One new rung between "dependency neighborhood" and "global package catalog": embed the query, cosine
against package and file summaries, take the top-k packages, and hand those to the existing lexical
and symbol strategies as a scope. Semantic evidence contributes to §16's ranking at the weight given
there for natural-language queries.

### Optional LLM exploration planner (§19)

§19 keeps this separate from routing, and so should the build order. It is for ambiguous
architecture-level questions:

> Find where we compensate an order after inventory reservation succeeds but payment authorization
> fails.

The planner proposes concepts, candidate terms, and likely scopes; the normal deterministic search
then executes those hypotheses. It is **expensive, optional, and invoked only when ambiguity
remains** — never on every search (§19: *"Do not use an LLM classifier on every search"*).

Build it only if 09's traces show a residual cluster of multi-concept architectural queries that
semantic routing also fails on. It is a separate gate from this document's, and probably a separate
document.

---

## Files

**Added:** `pluto-explore/src/semantic/mod.rs`, `summaries.rs`, `embeddings.rs`, `search.rs`;
`pluto-explore/src/cache/schema.rs` gains the `summaries` table via a normal forward migration.

**Modified:** `pluto-explore/src/search/scope.rs` (the new rung), `rank.rs` (semantic evidence),
`pluto-engine/src/config.rs` (`[explore.semantic]`).

## Verification

1. **Derived-vs-LLM summaries** — A/B on routing accuracy over 09's natural-language tasks. If
   derived wins or ties, the LLM path is not built.
2. **Routing accuracy** — for each natural-language task, does the top-k package set contain the
   ground-truth file's package? Report recall@1 and recall@3. This is the metric this document lives
   or dies by, and it needs no agent run.
3. **Staleness** — change a package's README; assert exactly that summary regenerates and no other.
4. **Model-change isolation** — switch embedding model; assert old vectors are not reused.
5. **Degradation** — no embedding provider configured: the ladder works, no errors, no user-visible
   change.
6. **Cost** — embeddings generated and tokens spent for a full pluto index, and for one large repo.
   Report it; if it is large at this granularity, the granularity is wrong.
7. **End-to-end re-gate** — re-run 09 with semantic routing on. It must clear the same bar.

## Out of scope

No chunk-level code embeddings, no vector database, no ANN index, no continuous background indexing,
no LLM planner (separate gate). §38's entire argument is that these are what make global RAG
expensive, and none of them are needed for routing.
