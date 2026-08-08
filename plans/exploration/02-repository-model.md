# 02 — Repository Model

**Source doc:** §12, §29–32, §42 Phase 1 · **Depends on:** 01 · **Deliverable:**
`Repo::open`, `repo.packages()`, `repo.changed_files()`, `repo.blob_id(path)`

## What exists today

Nothing. There is no git library in the workspace (`git2`/`gix` both absent; `.git` appears only as a
directory name skipped at `pluto-engine/src/tools/fs/list.rs:39`). `ExecutionContext` takes a
workspace root as a *parameter* and canonicalizes it for sandboxing (`tools/context.rs:88`) — it
never searches upward for a marker file, and `bootstrap.rs` simply uses `env::current_dir()`.

## Core idea

Model repository state as **a base commit plus a dirty working-tree overlay** (§31):

```
HEAD abc123                   working tree
  ├── foo.rs → blob A           └── bar.rs → blob D
  ├── bar.rs → blob B
  └── baz.rs → blob C         current view: foo=A, bar=D, baz=C
```

Artifacts for A and C stay valid; only D needs analysis. This is what makes branch switches cheap
(§32) and what makes the cache in 03 worth having.

---

## Design

### Blob identity

```rust
/// Content hash of a file. Blake3 of the raw bytes — not git's OID, which
/// hashes a `blob <len>\0` prefix and is unavailable for untracked files.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct BlobId([u8; 32]);
```

One namespace for every file, tracked or not. Git is used to *avoid work*, never as the identity
source — mixing git OIDs for tracked files with our own hash for dirty ones would make the cache key
depend on whether a file happened to be committed.

`blake3` over the already-present `sha2`: roughly an order of magnitude faster on bulk content, and
hashing is the per-file cost that gates cold-open latency. (`sha2` stays where it is, in
`tools/fs/mod.rs`, serving a different purpose.)

### The stat cache — the thing that makes open fast

Hashing every file on every open is unacceptable on a large repo. Skip it the way git does:

```rust
struct StatKey { size: u64, mtime_ns: i128, inode: u64 }   // inode 0 on non-Unix
```

If a path's `StatKey` matches what the cache recorded, its `BlobId` is reused without reading the
file. **This is fail-safe by construction**: a stale hit requires a modification that preserves size,
mtime *and* inode. On a mismatch we re-hash, which is correct but slower — the failure mode is a
wasted read, never a wrong answer.

Deliberately *not* trusting git's index stat data directly: it's tuned for git's own racy-timestamp
rules, and reimplementing those subtleties is a bug farm. Our own table, invalidated conservatively,
is simpler and safe.

### Git integration

Needed operations are few: HEAD oid, the tracked-file list, and the changed-set between two commits.

**Use `gix`.** Pure Rust, so `cargo install pluto` needs no C toolchain — real value for a CLI. Wrap
it behind a narrow internal trait so the choice is reversible:

```rust
pub(crate) trait GitBackend: Send + Sync {
    fn head(&self) -> Result<Option<CommitId>>;
    fn tracked_paths(&self) -> Result<Vec<RepoPath>>;
    fn changed_between(&self, old: CommitId, new: CommitId) -> Result<Vec<RepoPath>>;
    fn worktree_status(&self) -> Result<Vec<(RepoPath, DirtyKind)>>;
}
```

**A non-git directory must work.** `GitBackend` has a `NoGit` implementation that reports no HEAD and
walks the filesystem for paths. Every git call site handles `None` HEAD as a normal case, not an
error — pluto is frequently pointed at directories that are not repositories.

### Package discovery

Marker-file walk (§12), bounded in depth and honouring `.gitignore` via `ignore::WalkBuilder` (already
a dependency, with the `sort_by_file_path(Path::cmp)` determinism convention from `search.rs:139`).

```rust
pub struct Package {
    pub id: PackageId,           // "pluto-engine"
    pub root: RepoPath,          // "pluto-engine"
    pub language: Option<Language>,
    pub dependencies: Vec<PackageId>,   // intra-repo only
    pub metadata: PackageMetadata,
}
```

V0 recognises `Cargo.toml` only, parsing `[workspace] members`, `[package] name`, and the `path`
dependencies that form intra-repo edges. Third-party dependencies are recorded but not treated as
graph nodes — §11 wants the catalog to answer *"where should I start?"*, and crates.io packages are
not places to look.

The `Package` struct is language-neutral from day one so `package.json`/`go.mod` detection is a new
`PackageDetector` impl rather than a refactor. Only the Cargo detector is registered in V0.

**Degenerate cases that must work:** no manifest anywhere (one implicit root package covering the
tree); nested workspaces; a `Cargo.toml` that fails to parse (warn, skip, keep going — a malformed
manifest in one corner must not fail `Repo::open`).

### Public API

```rust
impl Repo {
    /// `root` must already be canonicalized and sandbox-validated by the caller.
    pub async fn open(root: PathBuf, cache: Arc<ArtifactCache>) -> Result<Self>;

    pub fn root(&self) -> &Path;
    pub fn head(&self) -> Option<CommitId>;

    pub fn packages(&self) -> &[Package];
    pub fn package_containing(&self, path: &RepoPath) -> Option<&Package>;
    pub fn dependents_of(&self, id: &PackageId) -> Vec<&Package>;   // reverse edges, for 06

    /// Current content hash, honouring the working-tree overlay.
    pub async fn blob_id(&self, path: &RepoPath) -> Result<BlobId>;
    pub async fn read(&self, path: &RepoPath) -> Result<Arc<[u8]>>;

    /// Paths whose content differs from the last refresh. Drives 03's invalidation.
    pub async fn changed_files(&self) -> Result<Vec<RepoPath>>;

    /// Marks a path dirty without re-reading it (§30). Called after an edit.
    pub fn mark_dirty(&self, path: &RepoPath);

    /// Re-stats dirty paths and refreshes their blob ids. Lazy: §30 requires
    /// `edit, edit, edit → inspect` to reparse once, not three times.
    pub async fn refresh(&self) -> Result<RefreshReport>;
}
```

`RepoPath` is a newtype over a workspace-relative, forward-slash-normalized `String`. Absolute paths
never enter the model — they would leak machine layout into a machine-global cache and break on
Windows.

### Laziness and dirtiness

§30 is specific: after an edit, mark dirty and **do not reindex** — another edit is likely. Reparse
when the map is next queried. So `mark_dirty` only inserts into a `DashMap`-style dirty set;
`refresh` does the work, and is called at the top of any operation that needs current facts.

Wiring `mark_dirty` to actual edits happens in 08, once explore tools share a context with the fs
tools. Until then `Repo` detects changes by stat, which is correct but does redundant work.

---

## Files

**Added:** `pluto-explore/` — `Cargo.toml`; `src/lib.rs`; `src/repo/mod.rs` (`Repo`, `RepoPath`,
`CommitId`); `src/repo/git.rs` (`GitBackend`, `GixBackend`, `NoGit`); `src/repo/packages.rs`
(`PackageDetector`, `CargoDetector`); `src/repo/stat_cache.rs`; `src/blob.rs` (`BlobId`).

**Modified:** root `Cargo.toml` (add member — note 01 already removed `repomap`).

Dependencies: `gix` (default features off; `blob-diff` and `status` only), `blake3`, `ignore`,
`toml`, `serde`, `anyhow`, `thiserror`, `tokio`, `tracing`.

## Verification

1. **Fixture repos** under `pluto-explore/tests/fixtures/`: a single-crate tree, a Cargo workspace
   with intra-repo `path` deps, a tree with no manifest, and one with a deliberately malformed
   `Cargo.toml`. Assert the discovered package set and dependency edges for each.
2. **Git-backed tests** build a repo in a `TempDir` with `git init` + commits — never against pluto's
   own history, which changes.
3. **Overlay correctness:** commit a file, read `blob_id`; modify it in the worktree without
   committing; assert `blob_id` changes and the old one is still derivable from HEAD.
4. **Branch switch:** two branches differing in one file. `changed_files` after checkout reports
   exactly that file, and the other files' `BlobId`s are unchanged — this is the property 03 depends
   on for cross-branch cache reuse.
5. **Stat cache:** a file touched (`mtime` bumped, content identical) re-hashes to the same `BlobId`;
   a file rewritten with identical size and a forced-identical mtime is caught by the content re-hash
   that a size-or-mtime mismatch triggers. Document the known-safe residual case.
6. **No-git directory:** `Repo::open` on a plain directory succeeds, `head()` is `None`, packages are
   still discovered.
7. **Sandbox:** a symlink inside the workspace pointing outside is never followed into `blob_id` or
   `read`. Mirror the assertions at `tools/context.rs:272-317`.
8. **Performance:** `Repo::open` cold < 300 ms and warm < 50 ms on pluto itself; record actuals.

## Out of scope

No parsing, no symbols, no cache persistence (03 owns the SQLite layer — `Repo::open` takes an
`Arc<ArtifactCache>` and 02's tests pass an in-memory stub).
