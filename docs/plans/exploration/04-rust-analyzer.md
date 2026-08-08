# 04 — Language Analyzer (Rust)

**Source doc:** §8, §9, §10, §42 Phase 2 · **Depends on:** 03 · **Deliverable:**
`analyze(path) -> BlobArtifact`

§8: *"For V0, support one language well instead of several languages poorly."* That language is Rust.

## The distinction this document is built around

§9 is the critical architectural point: **parsed facts are not resolved relationships.**

Parsing `payments/refund.rs` yields stable local facts — it defines `RefundService`, imports
`LedgerWriter`, mentions `ledger.write`. These depend only on the file's bytes, so they cache
forever under a content hash.

The claim *`RefundService::execute` calls `LedgerWriter::write`* is a different kind of thing. It
depends on the crate graph, feature flags, glob imports, macro expansion, and trait dispatch. It is
resolved lazily in 06, cached weakly if at all, and carries a confidence score.

**This document extracts only facts.** No cross-file resolution. Anything requiring knowledge of
another file is out of scope here, and putting it here is the mistake that makes the cache wrong.

## What exists

`repomap/src/lib.rs` — an `AstParser` trait, `tree-sitter 0.26.9`, `tree-sitter-rust 0.24.2`, and a
single `@func_body` elision query. 01 deletes the crate; this document salvages the dependency pins
and the tree-sitter usage pattern, not the design. Note two production defects there to *not* carry
over: `Query::new(...).expect("Invalid Query")` (`lib.rs:25`) and
`.expect("Query must contain a @func_body capture")` (`:28`) — both panic on a malformed query, which
in pluto would take down a tool call mid-turn.

---

## Design

### Trait

```rust
pub trait LanguageAnalyzer: Send + Sync {
    fn id(&self) -> &'static str;                       // "rust"
    fn version(&self) -> &'static str;                  // participates in the cache key
    fn handles(&self, path: &RepoPath) -> bool;
    fn analyze(&self, path: &RepoPath, content: &[u8]) -> Result<BlobArtifact>;
}
```

`path` is passed for extension dispatch and error messages **only**. Nothing derived from it may
enter the artifact — see 03's no-workspace-specifics invariant.

### The cache key's version component

```rust
/// Bump on ANY change to queries, extraction logic, symbol-key format, or
/// artifact shape. Not bumping this serves symbols extracted by code that no
/// longer exists — the worst bug this design can have, and a silent one.
pub const ANALYZER_REVISION: u32 = 1;

fn version(&self) -> &'static str { concat!(env!("TS_RUST_VERSION"), "+r", ANALYZER_REVISION) }
```

A CI check greps the diff: if `src/analyze/rust/**` changed and `ANALYZER_REVISION` did not, fail.
This is cheap and catches the one mistake nobody catches in review.

### Queries compile once, and never panic

```rust
static SYMBOL_QUERY: OnceLock<Option<Query>> = OnceLock::new();
```

A query that fails to compile logs `tracing::error!` once and disables the analyzer — the agent falls
back to `search_files`, degraded but working. `Query` and `Parser` are not `Sync`; use a
`thread_local!` parser pool, and note that `analyze` is called from `spawn_blocking` so it is
synchronous by design.

### What is extracted

| Fact | Rust constructs |
|---|---|
| `symbols` | `fn`, `struct`, `enum`, `union`, `trait`, `impl` blocks and their items, `const`, `static`, `type`, `mod`, `macro_rules!` |
| `imports` | `use` trees, flattened; `extern crate`; `mod foo;` declarations |
| `exports` | visibility of each symbol (`pub`, `pub(crate)`, `pub(in path)`, private) |
| `references` | identifiers in expression position, call callees, method receivers, path segments, macro invocations |
| `inheritance` | `impl Trait for Type`, supertrait bounds, derive-macro names |

Each symbol carries a **byte range** (`start`, `end`) and a **name range** for precise highlighting.
Line/column are computed from `line_index` at presentation, per §7 — line numbers are display
metadata, never identity (§6).

### Symbol keys

Deterministic, stable, and human-legible enough to appear in a tool result:

```
fn:parse_args
struct:ExecutionContext
method:ExecutionContext::resolve_existing
trait:LanguageAnalyzer
impl:SqliteStore+HistoryStore
mod:tools::search
const:ANALYZER_REVISION
```

Rules: nested items qualify with `::`; inherent impls attribute methods to the type; trait impls use
`Type+Trait`; generic parameters are **not** part of the key (`Vec<T>` and `Vec<u8>` are one symbol);
a macro-generated item is not extracted at all.

Two symbols in one file can still collide (two `impl` blocks with the same method under `#[cfg]`
flags). Disambiguate by appending `#n` in source order, deterministically — the key must be a
function of content alone, or cross-branch cache reuse breaks.

### Robustness

- **Syntax errors are normal.** Agents read files mid-edit. tree-sitter always returns a tree;
  record `has_parse_errors: true` and extract from what parsed. Never fail the call.
- **Non-UTF-8 and binary** → `Ok` with an empty artifact, following `search.rs:260`'s streaming-abandon
  approach rather than failing.
- **Huge files** — respect `max_file_bytes`; above it, produce an empty artifact with a flag rather
  than a multi-second parse.
- **Macro-heavy code** produces sparse artifacts. That is correct: 06 assigns low confidence to edges
  it cannot see, and §25 exists precisely so the agent knows to grep instead.
- **Deep recursion** — tree-sitter is iterative, but our walk must be too. An explicit stack, not
  recursion, or a pathological file overflows.

### Integration

```rust
pub struct AnalyzerRegistry { analyzers: Vec<Arc<dyn LanguageAnalyzer>> }
```

V0 registers `RustAnalyzer` only. A path no analyzer handles yields `None` — callers treat it as
"lexically searchable, not structurally known", which is the honest answer and keeps `search_files`
useful for the rest of the tree.

Wiring: `Repo::blob_id(path)` → `ArtifactCache::get_or_insert(key, || spawn_blocking(analyze))`.
The cache handles single-flight; the analyzer is a pure function of bytes.

---

## Files

**Added:** `pluto-explore/src/analyze/mod.rs` (`LanguageAnalyzer`, `AnalyzerRegistry`),
`src/analyze/rust/mod.rs`, `src/analyze/rust/queries.scm`, `src/analyze/rust/symbols.rs`,
`src/analyze/line_index.rs`.

**Modified:** `pluto-explore/Cargo.toml` — `tree-sitter 0.26`, `tree-sitter-rust 0.24` (pins salvaged
from the deleted `repomap`); `build.rs` to emit `TS_RUST_VERSION`.

## Verification

1. **Golden artifacts.** `insta` snapshots (already a dev-dependency, used throughout
   `pluto-cli/src/ui/snapshots/`) of the full `BlobArtifact` for a handful of fixture files: a plain
   module, a trait plus two impls, a nested-`mod` file, a macro-heavy file, and a file with a
   deliberate syntax error. A query change then surfaces as a reviewable diff.
2. **Dogfood at scale.** Analyze every `.rs` file in pluto. Assert: zero panics, zero `Err`, and that
   the set of extracted top-level `fn` names for `pluto-engine/src/tools/mod.rs` is exactly
   `{build_registry}` plus the trait/impl items — a hand-checkable case.
3. **Property tests** (`proptest`): identical content ⇒ identical artifact (byte-for-byte after
   serialization); every byte range within bounds and `start <= end`; every symbol key non-empty and
   unique within its artifact; `line_index` monotonic with first entry 0.
4. **Determinism.** Analyze the same file 100× and across two processes; assert identical
   serialization. Any `HashMap` iteration order leaking into output fails here.
5. **Adversarial inputs.** Empty file; file of only comments; 10 MB single line; 5000-level nested
   expression; invalid UTF-8; a file that is just `fn`. All return `Ok`, none panic, none exceed a
   1-second timeout.
6. **Version gating.** Bump `ANALYZER_REVISION` in a test build; assert previously-cached artifacts
   are not returned.
7. **Performance.** 1k-line file < 15 ms; report throughput over all of pluto.

## Out of scope

No cross-file resolution, no call graph, no search, no other language. §10 is explicit: *"Do not
attempt perfect global call resolution."*
