# Permission Rule Grants: Research & Implementation Plan

## Status

**Shipped**, with three corrections to the design proposed below. The survey and
the diagnosis stand; the implementation in `pluto-engine/src/tools/grants.rs`,
migration 2, and `/permissions` differs from the "Implementation Changes"
section here in the following ways, and those differences are the current
contract:

1. **`ApprovalReason` remains part of rule identity.** The `resolve_grant`
   sketch below matches on `(tool, argv)` only and returns `rule.reason`. That
   is privilege widening: a grant recorded under `SandboxUnavailable` would
   authorize the same command under `ExplicitHostRequest`. The shipped matcher
   compares the reason too.
2. **Tools own their own grant key.** The sketch leaves argv extraction unowned
   ("shlex-split for bash; canonical path split for fs tools"), implying a
   `match tool_name` in the runner. `Tool::grant_key` puts it behind the trait,
   defaulting to a key that matches nothing, so a new approval-requiring tool
   fails closed rather than being forgotten.
3. **A shell command is not tokenized unless it is safe to.** `PermissionRule::matches`
   below would let `cargo test && rm -rf /` prefix-match a `cargo test` rule.
   Commands containing shell metacharacters become exact-match keys instead.

Smaller divergences: `AllowSession` keeps its process lifetime and persistence
is a separate `AllowWorkspace` decision (the sketch upgrades the existing one);
no `chrono` and no `shlex` dependency were added; the table is keyed on
workspace without a `session_id` column; and the matcher parses stored keys at
load rather than per call, so a malformed row is a logged skip instead of a
silently swallowed `Result`.

See `docs/ARCHITECTURE_PERMISSIONS.md` for the implemented design.

---

*Original research below, unchanged.*

## Summary of Research

### How modern terminal coding agents handle the three concerns

- **Cancellation** has converged on cooperative, durable interruption: the agent
  run is an actor loop, cancel is a *message* (not a thread kill), the loop aborts
  in-flight LLM streams and tool tasks, and finalizes durable history *before*
  acknowledging the cancel — persisting partial output, marking unresolved tool
  calls cancelled, and recording a typed interruption cause — so a resume never
  replays zombie work. Cancellation is also idempotent across processes: a stale
  `AwaitingLlm`/`ExecutingTools` state found in storage at boot is reconciled to
  `Idle` rather than resumed implicitly.
- **Resumable sessions** have converged on durable event-sourced transcripts:
  append-only messages (LLM, tool, user) in a store, with FSM state checkpointed
  alongside. Resume = load transcript, reconcile interrupted active state, replay
  a context snapshot to the model — never re-run provider/tool work. All three
  surveyed projects persist to local SQLite and expose `session list` /
  `-s <id>` / `session --resume`-style CLI.
- **Tool permissions** is the widest divergence, four escalating designs:
  1. **No permission layer; git is the safety net** (Aider) — auto-commit every
     change, `/undo` = git reset to the last aider commit.
  2. **One-shot approval only** (Pluto today) — exact retained batch, allow-once
     or deny.
  3. **Session-scoped rule grants** (OpenCode) — "always" pushes a
     `(permission, pattern) → allow` wildcard rule into an in-session ruleset
     evaluated per call.
  4. **Persisted, TTL'd, context-hashed grants** (Goose) — per-tool decisions
     keyed by a hash of the tool's arguments, written to disk with an expiry,
     plus a permission judge that can classify unknown calls.

### Comparison vs. Pluto

| Concern | **Pluto** (this repo) | **OpenCode** (anomalyco/opencode, TS) | **Aider** (Aider-AI/aider, Python) | **Goose** (block/goose, Rust) |
|---|---|---|---|---|
| Cancellation | Message-driven; abort per-tool handles + LLM token; atomic durable finalize before ack | `aborted` flag; `halt(DOMException("Aborted","AbortError"))`; tool results marked `interrupted: true` | `interrupt_input()` sets `self.interrupted`; prompt loop polls it | TUI Ctrl-C; session kill |
| Resume | SQLite transcript + `agent_states`; workspace-scoped `LatestIn`; reconcile-then-replay, never re-run work | SQLite (drizzle); `SessionStore.runnerContext(baselineSeq)` snapshot replay; `opencode -s <id>`, `session list/delete` | Markdown chat-history files + `--restore-chat-history`; `--session` name | SQLite `sessions.db` (sqlx, WAL, schema v16); `SessionConfig.resume`; refuses resume on provider/model change |
| Permissions | `Ask`/`AutoApprove`; exact-call allow-once; coarse session grant `(tool, reason)`; no cross-restart persistence | Rulesets + wildcard `evaluate()`; session-scoped `approved` rules (not persisted across restarts) | None — git auto-commit + `/undo`; `--yes-always` | `ToolPermissionStore` JSON: `tool:context_hash` → `allowed` + `expiry` (TTL); permission inspector/judge |

**Synthesis:** Pluto's cancellation and resumable-session machinery is already at
or above parity with the field. The clear gap is **permissions**: Pluto's only
persisted-ish grant is a coarse per-run `(tool, reason)` "allow for session" set.
OpenCode offers wildcard-pattern rule grants (but loses them on restart — that is
an open issue, #20066); Goose ships persisted TTL'd context-hashed grants.

## Recommendation

**Upgrade Pluto's session grant from `RwLock<HashSet<(String, ApprovalReason)>>`
to a rule-based, SQLite-persisted grant store evaluated at grant-resolution time —
replacing "allow this exact call" / "allow all `bash` for the session" with
"allow calls matching `(tool, pattern)` for up to T".**

Rationale: it is the highest-leverage, lowest-risk change on the current
architecture (no new FSM states, no full `SecurityManager` rewrite); it fixes
three observed defects (coarse allow-session grants, zero cross-restart
persistence, no expiry); it matches Goose's shipped design and OpenCode's
requested one (#20066); and it is already on Pluto's own roadmap
(`docs/ARCHITECTURE_PERMISSIONS.md`, `docs/ROADMAP.md`).

### Trade-offs

| | Gains | Costs / risks |
|---|---|---|
| UX | Prompt fatigue drops sharply; "always" means something; less friction in long autonomous runs | One more surface in the approval UI ("allow pattern"); users must understand patterns |
| Security | Granularity: `bash` + `["cargo","test"]` allowed while `bash` + `rm -rf` still asks; expiry stops grants decaying into "forever" | A careless `*` rule is as dangerous as today's allow-session; patterns must be matched on tokenized argv, never raw shell strings (shell features bypass string matching — Pluto's own docs make this exact point) |
| Persistence | Grants survive restarts (parity with Goose; closes OpenCode #20066) | A globally-stored grant table is a prompt-injection target — must scope grants to `WorkspaceKey` and keep them ask-capped for untrusted workspaces |
| Complexity | Small: one migration, one table, one evaluation function, one UI button | Wildcard matcher + argv tokenizer (e.g. `shlex`) are new deps; revocation story needed (`/permissions` list + delete) |

Design constraints baked in (from Pluto's own `docs/ARCHITECTURE_PERMISSIONS.md`):
never match against raw shell strings (tokenize argv, match prefixes); canonicalize
binary paths before direct execution; keep default resolution `NeedsAsk`; revocation
must be possible and visible; the sandbox runner and `ExecutionContext` workspace
confinement stay authoritative — a bad pattern degrades to a prompt, never to
weaker isolation.

## Implementation Changes

### 1. Migration — `pluto-engine/migrations/00000000000002_permission_grants.sql`

```sql
CREATE TABLE permission_grants (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    workspace  TEXT NOT NULL,          -- WorkspaceKey; never trust a repo outside it
    tool       TEXT NOT NULL,          -- "bash" | "write_file" | ...
    pattern    TEXT NOT NULL,          -- "*" or argv-prefix JSON, e.g. ["cargo","test"]
    reason     TEXT NOT NULL,          -- reuses ApprovalReason
    created_at TEXT NOT NULL,
    expires_at TEXT                    -- NULL = until revoked; set = TTL
);
CREATE INDEX idx_permission_grants_ws_tool ON permission_grants(workspace, tool);
```

### 2. Rule type — new `pluto-engine/src/tools/grants.rs`

```rust
use serde::{Deserialize, Serialize};
use crate::tools::ApprovalReason;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionRule {
    pub tool: String,
    /// JSON array of argv prefixes for `bash`, a path prefix for fs tools.
    pub pattern: String,
    pub reason: ApprovalReason,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl PermissionRule {
    pub fn is_active(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        self.expires_at.is_none_or(|exp| exp > now)
    }

    /// Tokenize, never match raw shell text.
    pub fn matches(&self, tool: &str, argv: &[String]) -> bool {
        if tool != self.tool { return false; }
        let pattern: Vec<String> = serde_json::from_str(&self.pattern).unwrap_or_default();
        if pattern.is_empty() { return false; }          // empty pattern can never auto-allow
        if pattern.first().is_some_and(|p| p == "*") { return true; }
        argv.len() >= pattern.len() && argv[..pattern.len()] == pattern[..]
    }
}
```

Note: `chrono` is not currently a direct dependency of `pluto-engine` (check
`Cargo.toml`); either add it or reuse the store's existing timestamp encoding.

### 3. Evaluation — replace `resolve_grant` in `pluto-engine/src/agent/runner.rs`

Current shape (verified): `policy.approval() == AutoApprove || session_grants.contains(&(tool_name, reason))`.

```rust
fn resolve_grant(
    policy: &ExecutionPolicy,
    rules: &[PermissionRule],
    now: chrono::DateTime<chrono::Utc>,
    tool_name: &str,
    argv: &[String],            // shlex-split for bash; canonical path split for fs tools
    reason: ApprovalReason,
) -> GrantResolution {
    if policy.approval() == ApprovalPolicy::AutoApprove { return GrantResolution::AutoApproved(reason); }
    let hit = rules.iter()
        .filter(|r| r.is_active(now))
        .find(|r| r.matches(tool_name, argv));
    match hit {
        Some(rule) => GrantResolution::AutoApproved(rule.reason),
        None       => GrantResolution::NeedsAsk(reason),
    }
}
```

### 4. Store plumbing

- Extend the private `crate::store::HistoryStore` trait and the sqlx `SqliteStore`
  impl with `save_grant(&self, session_id, rule)`, `load_grants(&self, workspace)
  -> Vec<PermissionRule>`, and `revoke_grant(&self, id)`.
- Replace `session_grants: RwLock<HashSet<...>>` on `AgentRunner` with
  `grants: RwLock<Vec<PermissionRule>>`, loaded once per session from the store
  (small table; refresh on write; no per-call DB hit).
- `resolve_grant` call sites (the `LlmCompleted` approval-reason pass) now pass the
  tokenized argv for `bash` (`shlex::split`) and the canonicalized target path for
  fs tools. New deps: `shlex`; optionally `wildmatch` or a hand-rolled matcher.

### 5. UI / ACP

- `AwaitingApproval` state, `ApprovalResolved`, and `ApprovalCallResolved` remain
  unchanged.
- The TUI approval prompt and ACP permission request gain a third decision beyond
  allow-once/deny: **"Allow for session: exact | pattern…"**, which resolves the
  retained batch *and* records a `PermissionRule` (`expires_at = now + TTL`, e.g.
  8h, or session lifetime). ACP keeps allow-for-session; both frontends can also
  submit a pattern directly.
- Add `/permissions` to list active grants for the workspace and delete by id.
- Headless mode still always denies (no trusted human channel); policy unchanged.

## Public Interfaces

- New `PermissionRule` type in `pluto-engine` (used by engine and frontends).
- New `save_grant` / `load_grants` / `revoke_grant` on the private store trait.
- New `/permissions` CLI command (list + revoke).
- Extended approval prompt: "allow once | allow for session | allow pattern".
- SQLite schema v7 (new `permission_grants` table); old databases remain readable
  via the forward-only migration.

## Test Plan

- Unit tests for `PermissionRule::matches`: exact argv-prefix match, prefix
  rejection, `*` wildcard, empty-pattern never allows, TTL expiry
  (`is_active` before/after `expires_at`).
- Unit tests for `resolve_grant`: policy auto-approve wins; rule hit returns
  `AutoApproved` with the rule's reason; no hit returns `NeedsAsk`; an expired
  rule is ignored.
- Engine integration: a grant recorded via `save_grant` survives a
  `History::resume` round-trip (in-memory store) and is honored on the next turn
  without a prompt; `revoke_grant` immediately restores `NeedsAsk`.
- TUI/ACP reducer scenarios: allow-pattern resolution persists the rule;
  `/permissions` lists and revokes; headless denies.
- Migration test: pre-v7 database upgrades without data loss; old sessions with no
  grants behave exactly as before.

## Appendix: Source URLs

All external snippets in this plan were verified by fetching the raw file from
GitHub during research (the quotes above match those fetches). Canonical URLs:

### OpenCode (anomalyco/opencode, default branch `dev`)

- Permission rule engine (`evaluate`, session-scoped `approved` rules, `reply`
  with once/always/reject + `CorrectedError`):
  https://github.com/anomalyco/opencode/blob/dev/packages/opencode/src/permission/index.ts
- Sub-agent permission rules (child sessions denying lead-only tools):
  https://github.com/anomalyco/opencode/blob/dev/packages/opencode/src/agent/subagent-permissions.ts
- Session store (SQLite via drizzle; `context` / `runnerContext(baselineSeq)`
  snapshot replay):
  https://github.com/anomalyco/opencode/blob/dev/packages/core/src/session/store.ts
- Cancellation (`aborted`, `halt(DOMException("Aborted", "AbortError"))`,
  `metadata.interrupted = true`):
  https://github.com/anomalyco/opencode/blob/dev/packages/opencode/src/session/processor.ts
- Session CLI (`opencode session list/delete`):
  https://github.com/anomalyco/opencode/blob/dev/packages/opencode/src/cli/cmd/session.ts
- Feature request: persist "Allow always" across sessions (currently
  session-scoped only):
  https://github.com/anomalyco/opencode/issues/20066
- SQLite storage layer issue (full SQLite wrapper):
  https://github.com/anomalyco/opencode/issues/13202
- Resume behavior from any directory (`opencode -s <session-id>`):
  https://github.com/anomalyco/opencode/issues/28581

### Aider (Aider-AI/aider, default branch `main`)

- CLI flags — `--restore-chat-history`, `--chat-history-file`
  (`.aider.chat.history.md`), `--input-history-file`, `--llm-history-file`,
  `--yes-always`:
  https://github.com/Aider-AI/aider/blob/main/aider/args.py
- Auto-commit and undo hint (`auto_commits=True`, `show_undo_hint()`):
  https://github.com/Aider-AI/aider/blob/main/aider/coders/base_coder.py
- `/undo` implementation (git-revert-based, refuses multi-parent/uncommitted):
  https://github.com/Aider-AI/aider/blob/main/aider/commands.py
- Git wrapper (`GitRepo`, `commit()`):
  https://github.com/Aider-AI/aider/blob/main/aider/repo.py
- Cancellation (`interrupt_input`, `self.interrupted`, `get_input`):
  https://github.com/Aider-AI/aider/blob/main/aider/io.py
- Repository map (tree-sitter symbol graph, `--map-tokens`, `--map-refresh`):
  https://github.com/Aider-AI/aider/blob/main/aider/repomap.py

### Goose (block/goose, default branch `main`)

- Session manager (sqlx SQLite `sessions.db`, WAL, schema v16,
  `create/get/update/list/delete/copy/import/export`):
  https://github.com/block/goose/blob/main/crates/goose/src/session/session_manager.rs
- Session CLI and interactive removal/listing:
  https://github.com/block/goose/blob/main/crates/goose-cli/src/commands/session.rs
- Resume (`SessionConfig.resume`, refuses resume on provider/model change under
  provider-managed context):
  https://github.com/block/goose/blob/main/crates/goose-cli/src/session/builder.rs
- Permission store (`ToolPermissionRecord` with `context_hash` + `expiry` TTL,
  atomic temp-file save, `cleanup_expired` on load):
  https://github.com/block/goose/blob/main/crates/goose/src/permission/permission_store.rs
- Permission module (`PermissionInspector`, `PermissionJudge`, `GooseMode`):
  https://github.com/block/goose/blob/main/crates/goose/src/permission/mod.rs

### Pluto (this workspace)

- Agent runner (cancel arms, `finalize_interrupted_prompt_turn`, `resolve_grant`,
  `session_grants`): `pluto-engine/src/agent/runner.rs`
- Resume/reconcile (`History::resume`, `SessionSelector`, `InterruptionCause`):
  `pluto-engine/src/history.rs`
- Execution policy and path confinement (`ApprovalPolicy`, `ExecutionContext`):
  `pluto-engine/src/tools/context.rs`
- SQLite schema (v4/v6 tables): `pluto-engine/migrations/00000000000001_initial.sql`
- Permission architecture notes (aspirational `SecurityManager`, argv patterns,
  TTL grants): `docs/ARCHITECTURE_PERMISSIONS.md`, `docs/ROADMAP.md`
