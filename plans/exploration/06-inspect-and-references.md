# 06 — Inspect, References, Neighbors

**Source doc:** §10, §24, §25, §47, §42 Phases 4–5 · **Depends on:** 05 · **Deliverable:**
`inspect`, `references`, `neighbors`, `read`

Phases 4 and 5 are combined: `references` is `inspect` plus a bounded candidate search, and they
share the resolution layer entirely. Splitting them would mean building that layer twice.

---

## `inspect` — structure without source

The point is to answer "what is this and what does it touch?" **without spending the tokens of
reading it**. §28's lifecycle has the agent call `inspect` twice before ever calling `read`.

```rust
pub struct EntityInfo {
    pub entity: EntityRef,
    pub kind: SymbolKind,
    pub signature: Option<String>,     // the declaration line, not the body
    pub doc: Option<String>,           // leading /// comment, truncated
    pub location: Location,            // path + derived line range, display only
    pub package: Option<PackageId>,
    pub imports: Vec<Import>,
    pub outbound: Vec<Symbol>,         // symbols this one mentions
    pub related_tests: Vec<EntityRef>,
    pub size: SizeHint,                // lines and bytes, so the agent can budget a read
    pub stale: bool,                   // the ref's blob no longer matches the file
}
```

`size` earns its place: it lets the agent decide between `read(entity)` and a ranged `read_file`,
which is directly the irrelevant-bytes metric 01 measures.

`related_tests` uses cheap Rust conventions — `#[test]` and `#[cfg(test)]` items in the same file, a
sibling `tests/` module, a `tests/` directory in the same package — with the matching heuristic
recorded as provenance. It is a hint, not a claim.

**Staleness:** if `entity.blob` no longer matches the file's current `BlobId`, re-resolve by symbol
key against the new artifact and set `stale: true`. If the symbol is gone, say so plainly. Silently
reporting positions from a version of the file that no longer exists is the failure mode §6's
blob-carrying references exist to prevent.

---

## `references` — lazy, bounded, honest

§10 spells out the algorithm and §47 gives the pseudo-code. The design commitment is that **no
reference database is ever built.**

```
1. resolve the declaration (inspect)
2. infer likely dependent scope    <- the step that makes this scale
3. lexical candidate search for the bare name in that scope
4. parse candidate files (cache-backed, single-flighted)
5. AST-filter: drop matches in comments, strings, unrelated bindings
6. resolve what can be resolved; attribute confidence to the rest
7. rank by confidence, return with provenance
```

### Step 2 is the whole trick

`inferLikelyDependents(package)`:

- **private symbol** → its own file, then its own module
- **`pub(crate)`** → its own package only
- **`pub`, package is a leaf** → its own package plus direct reverse-dependencies
- **`pub`, package is widely depended on** → reverse-dependency closure, breadth-first, budget-capped

02's `dependents_of` supplies the reverse edges. Rust's visibility rules make this unusually sound —
a `pub(crate)` symbol genuinely cannot be referenced outside its crate, so the narrowing is a
correctness fact rather than a heuristic. Say so in the result's provenance, because the agent should
trust that case completely and the widely-depended-on case much less.

### Step 5 is where this beats grep

Grep on `write` in a Rust repo returns hundreds of lines of noise. AST filtering drops matches inside
comments, string literals, unrelated field names, and shadowed local bindings — using facts already
in the cached artifact, at no parse cost after the first visit. The 01 metric this moves is
`source_bytes_loaded`.

### Confidence and provenance (§25)

```rust
pub struct Reference {
    pub at: EntityRef,
    pub context: String,          // the matching line, trimmed
    pub relation: RelationType,
    pub confidence: f32,
    pub provenance: Provenance,   // ExactResolution | VisibilityScoped | AstFiltered | LexicalOnly
}
```

| Situation | Confidence | Why |
|---|---|---|
| unique name, unambiguous import, same crate | 0.95 | resolution is essentially certain |
| unique name, glob import in the file | 0.75 | probable, not provable |
| common method name on an unresolved receiver | 0.45 | `write` on *something* |
| inside a macro invocation | 0.30 | expansion not modeled |
| lexical match, AST-valid, unresolvable | 0.25 | better than grep, worse than a fact |

§25's payoff is behavioral: the agent follows high-confidence edges directly and greps low-confidence
ones before relying on them. That instruction goes in the tool description in 08, and the numbers
must be calibrated in 09 rather than left at these guesses.

**Always report what was not searched.** A `references` result that examined 3 of 40 reverse-
dependencies because it hit its budget must say so. An agent that believes it has seen every caller,
and hasn't, ships a breaking change — this is the single most dangerous possible output of this
engine, and the summary footer is what prevents it.

---

## `neighbors` — bounded graph expansion

```rust
pub fn neighbors(entity: EntityRef, relations: &[RelationType], depth: u8) -> GraphFragment
```

`depth` is capped at 2 and defaults to 1. §21's priority function orders expansion:

```
priority = relevance × confidence ÷ exploration_cost
```

so a cheap high-confidence neighbor is expanded before an expensive speculative one. The frontier
lives in 07; `neighbors` is the operation that feeds it.

### Relation types (§24)

Start with what the Rust analyzer can actually see: `defines`, `imports`, `calls`, `implements`,
`derives`, `tests`, `build_dep`. The enum is open to §24's architectural edges (`publishes`,
`http_handler`, `reads_table`) but **none are emitted in V0** — inferring them needs framework
knowledge that belongs in document 11, and emitting a guessed `http_handler` edge is worse than
emitting none.

---

## `read` — source, finally

```rust
pub fn read(entity: EntityRef) -> SourceContent
```

Reads exactly the entity's byte range, not the file. This is the operation the other three exist to
defer: by the time the agent calls it, it knows the entity is relevant, how big it is, and why.

Honours `max_output_bytes` with the truncate-at-end-plus-cursor contract, and reports the derived
line range so the agent can follow up with a ranged `read_file` if it wants more.

---

## Resolution caching (§33 L2)

Resolved relationships are **revision-scoped, not content-addressed** — they depend on the crate
graph, feature flags, and the dirty set, none of which are properties of a single file's bytes. So
they live in memory, keyed by `(head, dirty_set_hash, config_hash)`, and are dropped wholesale on any
change. They are never written to the SQLite artifact cache; conflating the two lifetimes is how a
content-addressed cache starts serving wrong answers.

---

## Files

**Added:** `pluto-explore/src/graph/mod.rs` (`GraphEdge`, `RelationType`, `Provenance`),
`inspect.rs`, `references.rs`, `neighbors.rs`, `read.rs`, `resolve.rs` (import resolution, visibility
rules, confidence scoring), `scope_infer.rs` (`infer_likely_dependents`).

## Verification

1. **`inspect` golden files** for a free function, a trait method, a trait impl, a `pub(crate)` item,
   and a symbol in a file with syntax errors.
2. **Staleness** — inspect an entity, modify the file, inspect the same ref again. Assert
   `stale: true`, correct re-resolution by key, and a clear result when the symbol was deleted.
3. **Visibility narrowing** — fixture workspace with three crates. A `pub(crate)` symbol's reference
   search must touch **zero files outside its crate** (assert on the files-parsed counter, not just
   on the results). This is the correctness claim the scaling story rests on.
4. **AST filtering, measured** — a fixture where the symbol name also appears in a comment, a string
   literal, a doc comment, and an unrelated struct field. Assert `references` returns only the real
   ones, and record the precision delta against raw `search_files` on the same fixture. **That delta
   is the number this document exists to produce.**
5. **Confidence calibration** — hand-label references in a fixture; assert reported confidence
   correlates with correctness and that no wrong reference exceeds 0.8.
6. **Budget honesty** — force a tiny budget; assert results are partial, `budget_exhausted` is set,
   and the summary names how many scopes went unsearched.
7. **Concurrency** — 20 concurrent `references` calls over overlapping scopes; assert no deadlock and
   that the artifact cache's single-flight counter shows each blob parsed once.
8. **Dogfood** — `references` on `ExecutionContext::resolve_existing` must find the call sites in
   `search.rs:77` and the fs tools, and must not report the string mentions in test names.
9. **Performance** — mid-sized symbol < 2 s including candidate parsing.

## Out of scope

No global call graph (§10, §39), no LSP or SCIP (11), no framework-specific edges (11), no
cross-language resolution.
