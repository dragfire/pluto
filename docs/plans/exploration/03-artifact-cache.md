# 03 — Blob Artifact Cache

**Source doc:** §7, §33, §34, §42 Phase 2 · **Depends on:** 02 · **Deliverable:** `ArtifactCache`

§7 calls this "the foundational scalability mechanism", and it is the one component whose correctness
is structural rather than tested-in: artifacts keyed by content hash **cannot** go stale. There is no
invalidation logic to get wrong, because a changed file is a different key.

## What exists to build on

`pluto-engine/src/store/sqlite.rs` is a well-built sqlx/SQLite layer with a forward-only migration
system gated on `schema_meta.version`, idempotent re-entry, `pragma_table_info` column checks, and
WAL enabled. Copy its shape exactly. Note its `:memory:` handling (`sqlite.rs:38`): in-memory
databases are per-connection, so the pool is capped at 1 connection — the cache needs the same
special case for tests.

## Where the cache lives

**`ProjectDirs::from("", "", "pluto").cache_dir()/artifacts.db`** — machine-global, shared across
every workspace, branch, and worktree.

This is the point of content-addressing (§7): `branch A: foo.rs → 8fc21`, `branch B: foo.rs → 8fc21`,
`branch C: copied/foo.rs → 8fc21` all reuse one artifact. A per-workspace cache would throw that
away, and a cache next to `pluto.db` (which lives in the CWD) would be worse still.

`directories` is already a dependency, but `cache_dir()` is currently unused — `bootstrap.rs:38` only
reaches for `data_dir()` for logs. Overridable via `[explore] cache_path` and by `PLUTO_CACHE_DIR`
for tests and sandboxed CI.

---

## Schema

```sql
CREATE TABLE IF NOT EXISTS artifacts (
    blob_hash        BLOB NOT NULL,      -- 32-byte BlobId, not hex: 32 bytes beats 64
    analyzer_id      TEXT NOT NULL,      -- "rust"
    analyzer_version TEXT NOT NULL,      -- "<crate semver>+<ANALYZER_REVISION>"
    codec            TEXT NOT NULL,      -- "json" | "json.zst"
    artifact         BLOB NOT NULL,
    byte_len         INTEGER NOT NULL,   -- source length, for eviction accounting
    created_at       INTEGER NOT NULL,
    last_used_at     INTEGER NOT NULL,
    PRIMARY KEY (blob_hash, analyzer_id, analyzer_version)
);
CREATE INDEX IF NOT EXISTS idx_artifacts_lru ON artifacts(last_used_at);

CREATE TABLE IF NOT EXISTS stat_cache (
    repo_id   TEXT NOT NULL,             -- hash of the canonical workspace root
    path      TEXT NOT NULL,             -- workspace-relative, forward slashes
    size      INTEGER NOT NULL,
    mtime_ns  INTEGER NOT NULL,
    inode     INTEGER NOT NULL,
    blob_hash BLOB NOT NULL,
    PRIMARY KEY (repo_id, path)
);

CREATE TABLE IF NOT EXISTS schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
```

**`analyzer_version` in the primary key is the load-bearing detail.** Change a tree-sitter query and
every artifact it produced must become unreachable — not overwritten, unreachable, so a rollback to
the previous binary finds its own artifacts intact. Old rows age out via LRU. This is the mechanism
that prevents the single nastiest bug class in this design: silently serving symbols extracted by
code that no longer exists.

`stat_cache` is separated from `artifacts` because it is repo-scoped and disposable, while artifacts
are global and valuable. Losing `stat_cache` costs a re-hash; losing `artifacts` costs a re-parse.

### Encoding

`serde_json` initially, with a `codec` column so the choice is revisable without a migration.
Debuggability during 04–06 development is worth real bytes — `sqlite3 artifacts.db` and reading an
artifact is a genuine convenience while symbol extraction is being tuned. Measure the DB after the
first full run of pluto; if it exceeds ~100 MB, switch to `json.zst` (existing rows keep working,
since `codec` is per-row) or `postcard`.

---

## API

```rust
pub struct ArtifactCache { pool: SqlitePool, inflight: InflightMap, budget: CacheBudget }

impl ArtifactCache {
    pub async fn open(path: &Path, budget: CacheBudget) -> Result<Self>;

    /// Get, or compute-and-store on miss. Concurrent callers for the same key
    /// produce exactly one `compute` call.
    pub async fn get_or_insert<F, Fut>(
        &self,
        key: ArtifactKey,
        compute: F,
    ) -> Result<Arc<BlobArtifact>>
    where
        F: FnOnce() -> Fut + Send,
        Fut: Future<Output = Result<BlobArtifact>> + Send;

    pub async fn get(&self, key: &ArtifactKey) -> Result<Option<Arc<BlobArtifact>>>;
    pub async fn stat_lookup(&self, repo: RepoId, path: &RepoPath, stat: StatKey) -> Option<BlobId>;
    pub async fn stat_record(&self, repo: RepoId, path: &RepoPath, stat: StatKey, id: BlobId) -> Result<()>;
    pub async fn evict_if_over_budget(&self) -> Result<EvictionReport>;
    pub fn stats(&self) -> CacheStats;   // hits, misses, inflight-joins, bytes
}
```

### Single-flight

Non-negotiable. Tool calls in one turn run concurrently (`agent.rs:1108`), so a `references()` call
that fans out over 40 candidate files will frequently want the same blob twice.

```rust
type InflightMap = Mutex<HashMap<ArtifactKey, Weak<tokio::sync::Notify>>>;
```

First caller inserts a `Notify` and computes; later callers upgrade the `Weak`, await, then re-read
from the cache. `Weak` is what makes the map self-cleaning — the existing per-path lock map at
`pluto-engine/src/tools/fs/mod.rs:154` is the pattern to copy, minus its flaw: that one is a
process-global `HashMap<PathBuf, Arc<Mutex<()>>>` that never shrinks. Ours must not have unbounded
growth, and a test asserts the map returns to empty after a burst.

### In-memory L0

SQLite point lookups are fast but not free, and an exploration session touches the same hot artifacts
repeatedly. Put a bounded `moka` (or hand-rolled LRU) cache of `Arc<BlobArtifact>` in front, sized by
count (default 512). `Arc` means the session graph in 07 can hold artifacts without copying them.

This gives §33's layering concretely: **L0** in-memory artifacts → **L1** SQLite artifacts →
**L2/L3** resolution and search caches (05/06) → **L4** task graph (07).

### Writes are idempotent

`INSERT OR IGNORE`. Content-addressed keys mean two racing writers producing the same artifact is
harmless; there is no last-write-wins hazard, and no transaction needed beyond the single statement.

### Eviction

LRU on `last_used_at`, triggered on open and after every N inserts, never on the hot path. Budget
defaults to 512 MB, configurable via `[explore] cache_max_bytes`. `evict_if_over_budget` deletes
oldest-first to 80% of budget (hysteresis, so it isn't re-triggered immediately) and runs
`PRAGMA incremental_vacuum`.

`last_used_at` is updated on read, but **batched** — an `UPDATE` per cache hit would turn a read-heavy
workload into a write-heavy one under WAL. Buffer touched keys and flush every few seconds or at
shutdown; LRU precision is not worth the write amplification.

### Failure is never fatal

A cache that cannot be opened — read-only filesystem, corrupt DB, disk full — degrades to a
pass-through that computes every time and stores nothing, with one `tracing::warn!`. The exploration
engine must work on a machine where the cache directory is unwritable. A corrupt DB detected on open
is renamed aside and recreated rather than surfacing to the user.

---

## `BlobArtifact`

Defined here, populated by 04:

```rust
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BlobArtifact {
    pub blob: BlobId,
    pub language: Language,
    pub analyzer_version: String,
    pub has_parse_errors: bool,

    pub symbols: Vec<SymbolDefinition>,
    pub imports: Vec<Import>,
    pub exports: Vec<Export>,
    pub references: Vec<RawReference>,
    pub inheritance: Vec<InheritanceEdge>,

    /// Byte offsets of line starts. Artifacts store byte ranges (§7); line and
    /// column are display metadata derived at presentation time.
    pub line_index: Vec<u32>,
}
```

Two invariants the type must uphold, enforced by property tests in 04:

- **No absolute paths, no repo paths, nothing workspace-specific.** The artifact describes *content*.
  A cache shared between workspaces must not leak one workspace's layout into another's results, and
  path-dependence would break the cross-branch reuse in §7's example.
- **Every byte range lies within the source.** A range that doesn't is a parser bug that would
  otherwise surface much later as a panic during a `read()`.

---

## Files

**Added:** `pluto-explore/src/cache/mod.rs` (`ArtifactCache`, `ArtifactKey`, `CacheBudget`),
`src/cache/schema.rs` (DDL + migrations, mirroring `store/sqlite.rs:92`), `src/cache/inflight.rs`,
`src/artifact.rs` (`BlobArtifact` and friends).

**Modified:** `pluto-explore/Cargo.toml` (`sqlx` with `sqlite`+`runtime-tokio`, `directories`,
`moka` or a hand-rolled LRU).

## Verification

1. **Round trip.** Insert and read back an artifact; assert deep equality.
2. **Version isolation.** Store under `analyzer_version` "a", then query under "b" → miss. Query "a"
   again → still hits. This is the rollback-safety property.
3. **Cross-path reuse.** Two different `RepoPath`s with identical content resolve to one `BlobId` and
   one artifact row — §7's headline claim, asserted directly.
4. **Single-flight.** Spawn 64 concurrent `get_or_insert` calls for one uncached key with a
   `compute` that increments an `AtomicUsize` and sleeps. Assert the counter is exactly 1, all 64
   receive the same `Arc`, and the inflight map is empty afterwards.
5. **Eviction.** Fill past a small budget; assert byte total drops to the hysteresis floor, the
   most-recently-used survive, and the DB file actually shrinks after vacuum.
6. **Degraded mode.** Point the cache at an unwritable directory; assert `open` succeeds, every
   `get_or_insert` computes, and nothing panics.
7. **Corruption recovery.** Write garbage over the DB file; assert `open` moves it aside and
   proceeds.
8. **Migration.** A DB created at version *n* opens under version *n+1* without data loss — mirror
   `a_pre_reasoning_store_migrates_and_reads_its_old_rows` (`store/sqlite.rs:355`).
9. **Concurrency under load.** 8 tasks × 200 mixed get/insert operations against one cache with no
   deadlock and no lost writes.
10. **Performance.** Cache hit < 1 ms; record actuals.

## Out of scope

No parsing (04), no resolution cache and no search cache — those are 05/06's L2/L3 layers and are
scoped to a revision rather than to content, which makes them a different design.
