# Long-Session Context Compaction & UX Plan

## Status

Proposed. Not yet implemented.

Combines the codebase compaction audit, an independent review by DeepSeek Pro
Latest (`~deepseek/deepseek-pro-latest`, run headless via `pluto run` in Rex),
and review responses verified against the worktree source. Supersedes the
forward-looking parts of `docs/plans/done/CONTEXT_BUDGET_AND_COMPACTION_UX.md`
(which already shipped its Phases 1–5 and explicitly deferred ratio calibration
and background compaction).

## 1. Goal and non-goals

Users on long-running tasks reach ~1B cumulative input tokens (the sum of
`prompt_tokens` over main, summarizer, and subagent requests). At that scale they
currently experience progressive local latency, prompt-cache misses, repeated
blocking summarizations, forgotten user constraints, and misleading UI telemetry.

The goal is to keep per-step local work bounded by **active** context (not total
archive size), reduce **uncached** prefill per request, and prevent lossy summary
loops from causing re-read spirals.

Non-goals for this plan:

- Live tokenization with per-model vocabularies.
- Deleting durable rows from SQLite. Covered rows remain for audit and review.
- Background/idle pre-compaction of summaries (deferred; see §9).
- Native Anthropic adapter work (Pluto's provider adapter is OpenAI-compatible
  chat completions).

## 2. What the code does today (verified references)

| Area | Current behavior | Reference |
|---|---|---|
| Modes | `summarize` (default), `trim` (alias `auto`), `off`. `off` keeps existing checkpoints active and disables automatic window bounds (explicit `max_history_bytes` still applies). | `pluto-engine/src/config.rs:130-181` |
| When it runs | `spawn_llm_task` calls `attempt_compaction` before **every** model request (every tool round-trip mid-turn), synchronously blocking the main call. | `agent/runner/tasks.rs:146` |
| Trigger | `active_bytes > budget * 70%` where `active_bytes` comes from `message_bytes` and `budget = (window - output_reserve - safety - overhead) * 3`. | `agent/runner/compaction.rs:160-169`, `context.rs:79-127` |
| Span & tail | Keeps newest `KEEP_RECENT_ENTRIES = 12` non-summary entries, tool-group safe. Summary input bounded by `budget - summary_overhead`. | `agent/compaction.rs:22`, `agent/runner/compaction.rs:205-262` |
| Summary model | Session's own model/provider, lowest summary reasoning effort, `max_tokens = 2048`, no tools, per-chunk silence timeout, **no overall wall-clock deadline**. | `agent/compaction.rs:23-56,179-233` |
| Composition | `pinned` (first and last covered user prompts; newest covered user dropped when tail has a user message) + active summary as `Role::System` + tail. Only summary with max `(covers_through_id, id)` is active. | `store/mod.rs:425-473`, `store/sqlite.rs:1527-1616` |
| Retry & abandonment | Suppression gap 12.5% → 25% → 50% of budget measured on **`durable_history_bytes`** (lifetime non-summary archive bytes). 3 consecutive failures abandon for the process lifetime (in-memory `Mutex` only). | `agent/compaction.rs:295-358`, `agent/runner/mod.rs:100-107` |
| Ineffective path | Checkpoint saved first; if `reclaimed < 25%` of budget it **stays active**, failure streak resets to 0, and suppression is only 12.5% durable growth. Never abandons. | `agent/runner/compaction.rs:397-423`, `agent/compaction.rs:338-344` |
| Overflow recovery | None. `ProviderError` has no context-length variant; HTTP 400 is non-retryable. Retryable errors re-send the identical assembled `history`. | `providers/mod.rs:61-178`, `agent/runner/tasks.rs:299-315` |

## 3. Root causes of 1B-scale degradation

1. **O(total durable archive) SQLite and JSON work on every model step.**
   `load_compacted` loads every row for the session via `load_identified` (no
   SQL `entry_kind` filter; summary filter applied in memory), decodes all rows,
   converts all covered rows into `Message` just to select ≤2 pinned prompts, and
   `attempt_compaction` clones the result again. This happens **even below the
   70% threshold**, so local latency grows monotonically with total session
   history regardless of checkpoint quality (`store/sqlite.rs:1472-1616`,
   `agent/runner/compaction.rs:139-142`).
   Compaction adds three more full-history passes per attempt:
   `checkpoint_boundary` (`sqlite.rs:1668-1709`), `covered_tool_call_ids` which
   re-parses all historical `tool_calls_json` (`sqlite.rs:1639-1665`), and a fourth
   `load_compacted` after `save_checkpoint`.
   `partial_assistant_text` similarly loads all child rows on subagent
   continuation (`agent/subagent/supervisor.rs:2733-2749`).
   Resume does `list_sessions()` (`GROUP BY` + `COUNT(*)`) for exact-ID lookup,
   loads history twice, and builds all replay blocks before `.take(12)`
   (`history.rs:317-355`, `pluto-cli/src/runtime/bootstrap.rs:175-201`,
   `ui/transcript/replay.rs:40-123`).

2. **Read-ledger invalidation bug in trim stage 2.**
   `trim_history` stage 1 records elided tool call IDs; stage 2's
   `history.drain` drops whole message groups without adding their tool call IDs
   to `elided_tool_calls` (`context.rs:575-593`). Dropped file reads stay marked
   visible in the ledger, so `read_file` can answer "unchanged" and withhold
   bytes the model no longer has.

3. **Cache instability and cold summarizer prefill.**
   - `thinking_session` in `encode_messages` is recomputed per request as
     `history.iter().any(|m| m.reasoning.is_some())` (`providers/openai.rs:529`).
     Compaction can remove every reasoning-bearing message; if the retained tail
     has only reasoning-less assistant turns, `thinking_session` flips to false,
     stripping `reasoning`/`reasoning_content` from retained assistant rows.
     That changes retained message serialization (prefix cache miss) and risks
     the DeepSeek `reasoning_content` 400 documented at `openai.rs:546-556`.
   - The summarizer uses a different system prompt and `tools = []`
     (`agent/compaction.rs:207-214`, `compaction.rs:218`), so provider prefix
     caching cannot reuse the main conversation prefix. It cold-prefills a large
     span on every compaction, then replacing the prefix busts the main cache.
   - In `Trim` fallback (and after abandonment), in-place tool-result elision
     mutates messages from the oldest end every turn (`context.rs:391-440`),
     breaking the prefix cache far earlier than chunked whole-message drops.
   - No `cache_control` or `prompt_cache_key` is emitted (`providers/openai.rs`).

4. **Summary quality and ineffective-compaction treadmill.**
   Rolling summary-of-summary with a fixed 2,048-token output cap compresses
   reasoning/decisions repeatedly. Only the first and newest covered user prompts
   are pinned (`context.rs:613-629`), so intermediate user corrections survive
   only as summary paraphrase. Forgotten constraints cause repeated work and file
   re-reads, which generate more input tokens. Ineffective checkpoints (e.g. when
   the 12-entry tail is large in bytes) never abandon and repeat every 12.5% of
   lifetime archive growth.

5. **Opaque and partly false UX.**
   - `Esc` during auto-compaction ends the turn (`runner/compaction.rs:327-331`).
     Any design that falls through to trim after `Esc` issues another model
     request (`runner/tasks.rs:138-146`).
   - `/compact` only sets mode (`ui/command/dispatch.rs:338-344`). Users cannot
     run compaction on demand or read the active summary (which is hidden behind
     a one-line notice after restart).
   - `Ineffective` reports `Context summarization failed … Trimmed instead`
     although a checkpoint was saved and is active (`ui/screen/agent.rs:178-188`).
   - State band says generic `Working`/`Waiting for model` while status segment
     says `Summarizing context…`. Meter briefly shows pre-compaction
     `context_tokens` until the next `StreamUsage` arrives.
   - TUI drops `cached_input_tokens` and `cache_write_tokens`
     (`ui/screen/agent.rs:76-88`). Cumulative `↑` mixes main/summary/child spend,
     counts cached input at full weight, is never persisted to SQLite (resets on
     resume; child spend gets added to a zeroed root), and formats 1B as `1000M`
     (`ui/components/status.rs:278-308`).

## 4. Design decisions and trade-offs resolved

| Topic | Decision | Reason / rejected alternative |
|---|---|---|
| `Esc` during auto-compaction | **Keep ending the turn.** Never fall through to trim on cancel. | Rejected `Esc → trim-and-continue`: trim is the preamble to a main model request, so it answers Esc with model spend. A separate explicit control MAY skip summarization later; not in early slices. |
| `Esc` during idle `/compact now` | Cancels **only** the summarization (its own `CancellationToken`), issues no further provider call. | Idle compaction has no user turn to preserve or abort. |
| Compaction trigger metric | Trigger primarily on **real reported `input_tokens`** of the last main request (+ rough estimate of appended tail since then) vs `context_limit_tokens`, with the byte threshold as fallback when usage is unavailable. | Avoids depending on an uncalibrated `bytes_per_token = 3` prior to know the window is full. Byte budget still guards assembly via `trim_history`. |
| Retry / suppression growth metric | Measure growth of **active uncovered history** (`active_history_bytes` from the SQL-scoped active view) since last attempt, never lifetime `durable_history_bytes` and never raw global `messages.id` deltas (rowids are shared across concurrent sessions). | `active_history_bytes` is O(tail) once loads are SQL-scoped and cannot drift across crashes like a separately maintained archive byte counter. |
| `durable_history_bytes` | Report-only stat in `ContextSnapshot`/`/context`, computed by a SQL aggregate at most once per prompt turn (or on demand), never used in retry/effectiveness gating. | Retry state MUST NOT depend on a cached counter that can diverge from inserts. |
| `load_compacted` SQL pinning | Preserve exact existing semantics: first covered user always pinned; newest covered user pinned **only if tail has no user message**; dedupe by row id. Add partial index `ON messages(session_id, id) WHERE role = 'user'`. | Raw two-query pin without the tail-user check reintroduces stale contradictory instructions. |
| User prompt pinning in checkpoints | Keep two tiers: always pin opening task + newest covered user prompt; additionally pin recent covered user prompts **within a hard byte cap** (`PINNED_USER_BUDGET_SHARE = 1/5` of budget), with oversized messages included by head + explicit truncation note (never silent). Pinned set changes only when a checkpoint commits. | Pinning *all* user messages verbatim unboundedly risks permanent ineffectiveness on pasted logs. Changing the pinned set only at checkpoint commit adds **no** per-turn cache misses between compactions. |
| Reasoning fields on wire | Keep dual `reasoning` + `reasoning_content` emission for now. Only persist and stabilize `thinking_session` so it never flips false mid-session (including after restart). | Sending both keys does **not** double `prompt_tokens` (provider reads one reasoning field); it doubles wire JSON bytes for reasoning and distorts `message_bytes`. Dropping one key prematurely risks 400s. Defer single-field to an explicit per-model capability, out of this plan's critical path. |
| Checkpoint undo/edit pointer | **Defer** `sessions.active_checkpoint_id` pointer and `/compact edit`. Ship `/compact now` and `/compact show` first (neither needs a pointer). | Compacting after an undo interacts non-trivially with boundary-advance checks (`candidate_boundary <= covers_through_id`). Do not build pointer semantics before summary quality is proven. |
| Manual compaction knobs | Keep threshold/reclaim/tail constants internal except optional `compaction_threshold_percent` if benchmarks show a need. | Avoid config sprawl before measurement. |

## 5. Boundaries, extension points, and failure modes

- **Boundary:** `HistoryStore` in `pluto-engine/src/store/mod.rs` owns SQL-scoped
  checkpoint/tail/pin retrieval and session metadata. `AgentRunner` owns trigger
  policy, retry suppression, and read-ledger invalidation. `OpenAiCompatibleProvider`
  in `pluto-engine/src/providers/openai.rs` owns wire encoding and error
  classification. `ContextState`/`TokenMeter` in `pluto-cli` render engine
  snapshots and usage without re-deriving policy.
- **Extension points:**
  - `ProviderError` gains `ContextLengthExceeded` (typed variant, closed error
    kind). Classification happens once in the OpenAI/OpenRouter adapter from the
    structured provider error code; the runner matches exhaustively on the typed
    variant and never matches provider prose strings.
  - Manual compaction requests enter the runner via `AgentInput::CompactNow` /
    `CancelCompactNow` (or equivalent typed command) and return a typed
    `ManualCompactionOutcome` rather than a boolean.
  - `/compact` CLI parsing classifies input once into a closed enum:
    `enum CompactAction { Mode(CompactionMode), Now, Show }`, matched exhaustively
    in dispatch. `CompactionMode` itself is unchanged.
- **Failure modes:**
  - SQLite index migration failure → typed `HistoryError` on connect/migrate;
    startup surfaces error rather than falling back silently.
  - Usage missing or stale (model switch) → trigger falls back to existing byte
    budget threshold; never uses another model's `input_tokens`.
  - Summarizer timeout (overall deadline or silence) or provider error → existing
    fallback to trim, but bounded by active-uncovered-growth suppression and
    truthful UI reporting.
  - Manual `/compact now` while session is busy → rejected immediately with a
    typed busy result and user notice; never queued to race auto-compaction.

## 6. Implementation slices

Each slice is an independently reviewable and mergeable PR. Slices 1 and 2 do
not depend on prompt-format changes. Slice 3 changes compaction policy only.

### Slice 1 — Correctness floor, usage persistence, and honest telemetry

1. **Stage-2 invalidation fix (`context.rs`).**
   `trim_history_with_protected_prefix` stage 2 MUST collect `tool_call_id`s and
   assistant `tool_calls[].id` from every message removed by
   `history.drain(protected_prefix_len..selected_start)` (excluding pin clones
   re-inserted at the protected boundary, which remain in context) and extend
   `TrimOutcome.elided_tool_calls` (keep the field name to minimize churn and
   document that it covers both elided and dropped calls). The runner's existing
   `for call_id in &prepared.invalidated_calls { forget_call }` loop then covers
   both stages.
2. **Persist `thinking_session` per session.**
   Migration adds `thinking_session INTEGER NOT NULL DEFAULT 0` to `sessions`.
   Set to 1 transactionally when persisting the first assistant message carrying
   non-empty reasoning for the session; loaded into `AgentRunner` on init and
   passed to the provider via a new `LlmRequestOptions.thinking_session: bool`
   field (`LlmRequestOptions` already flows through `request_payload` into
   `encode_messages`). `encode_messages` uses `options.thinking_session ||
   history.iter().any(|m| m.reasoning.is_some())`, so an established thinking
   session never reverts to false after compaction or restart, and `ModelCompactor`
   keeps its default (`false`) summary options.
3. **Persist token usage per session (`usage_events` table).**
   Columns: `id`, `session_id`, `kind` (`'main' | 'summary'`), `model`,
   `input_tokens`, `cached_input_tokens`, `cache_write_tokens`, `output_tokens`,
   `created_at_ms`. Child subagent sessions record their own `session_id`.
   Written when usage is observed (`StreamUsage` for main; `AuxiliaryUsage` for
   summary). On session open/resume, `TokenMeter` is initialized from persisted
   totals for that session (root main+summary) plus restored child totals through
   a single explicit path so child totals are never double-added.
4. **Honest `Ineffective` outcome.**
   Stop routing `CompactionFailure::Ineffective` through `compaction_failed` as a
   failure that trimmed. Emit `ContextCompacted` extended with `effective: bool`
   (or a distinct `ContextCompactionLowRelief` event — prefer `effective: bool`
   with exhaustive match updates so schema stays compact) and a UI message that
   states a checkpoint was saved, how much was reclaimed, and that it remains
   active. `pluto.events` schema bump/field follows existing event versioning
   conventions.
5. **Small UX/telemetry fixes.**
   - `compact()` formats `1.2B` (`>= 1_000_000_000`).
   - `ContextState` on `ContextCompacted` immediately updates displayed context
     pressure / estimated occupancy (or clears stale pre-compaction occupancy to
     "compacting done, awaiting usage") so the meter does not flash pre-compaction
     tokens after success.
   - TUI stores `cached_input_tokens` / `cache_write_tokens` per last main request
     and cumulative cached total in `TokenMeter`; `/context` prints last-request
     cache hit % and session cached vs uncached totals, plus root/summary/child
     breakdown.
   - `/context` keeps byte snapshot lines and labels them as byte estimates.

### Slice 2 — SQL-scoped history loads and O(tail) per-step work

1. **Rewrite `load_compacted` (`store/sqlite.rs`).**
   - Migration: partial index `CREATE INDEX idx_messages_session_user_id ON messages(session_id, id) WHERE role = 'user'`.
     Existing `(session_id, entry_kind, id)` index serves checkpoint lookup and
     summary exclusion.
   - Query active checkpoint (unchanged rule: `ORDER BY covers_through_id DESC, id DESC LIMIT 1`).
   - Query uncovered tail directly: `WHERE session_id = ? AND id > ? AND entry_kind != 'summary' ORDER BY id`
     (when no checkpoint: `WHERE session_id = ? AND entry_kind != 'summary' ORDER BY id`).
     Compute `tail_has_user` in memory from the loaded tail (no extra query).
   - Query opening covered user (`ORDER BY id ASC LIMIT 1` for `role='user' AND id <= covers_through_id`);
     query newest covered user (`ORDER BY id DESC LIMIT 1`) only when `!tail_has_user`;
     dedupe by `MessageId` in Rust.
   - Compute `active_summary_covered_entries` via `SELECT COUNT(*) ... WHERE id <= covers_through_id AND entry_kind != 'summary'`.
   - `durable_history_bytes` computed via SQL aggregate once per prompt turn for
     `ContextSnapshot` reporting (never from materializing covered rows). Do not
     call `.clone()` on `CompactedHistory` in `attempt_compaction`; consume it
     (`into_messages` moves `tail` and `pinned`, borrowing summary content once).
2. **Scope boundary and tool-ID queries.**
   - `checkpoint_boundary(session_id, keep_recent, max_tail_bytes)`: add a byte
     ceiling for the retained tail (default `budget / 4`, passed by caller).
     Select candidate rows newest-first up to `keep_recent` entries and within
     `max_tail_bytes` (always keeping at least the final tool-call group), or scan
     backward from the newest uncovered rows rather than materializing all
     non-summary rows from row 0. Preserve tool-group safety (`pending` empty at
     boundary). Compute boundary over uncovered rows only (`id > previous_cover`).
   - `covered_tool_call_ids(session_id, boundary)`: keep the range `id <= boundary`
     so legacy checkpoints predating full invalidation are still covered, but
     select only `tool_calls_json, tool_call_id` from SQLite and parse
     `tool_calls_json` in a single pass without constructing `HistoryEntry` or
     `Message` structs. Cache invalidation is idempotent (`forget_call` on an
     already-forgotten ID is a no-op).
   - `partial_assistant_text` (`supervisor.rs`): filter `id > history_start_message_id`
     in SQL instead of loading all child rows.
3. **Active-view retry bookkeeping.**
   - Persist `CompactionRetry` (failure count, suppression baseline active bytes,
     abandonment flag) in session metadata (small `session_compaction_state` table
     or `sessions` columns) so restart does not reset a broken summarizer loop.
   - Suppress retries on growth of **active uncovered bytes** from the loaded
     active view since last attempt, replacing `durable_history_bytes`.
4. **Resume without global scans or double loads.**
   - `History::resume` / `SessionSelector::Id`: query session row directly by ID;
     only call `list_sessions()` for interactive listing (`--sessions`).
   - Add keyset-paginated `load_entries_page(session_id, before_id, limit)` (or
     equivalent store method). TUI bootstrap loads only the most recent page
     needed for initial replay (e.g. 2× display limit to absorb non-replayable
     rows, fetching another page only if replay yields fewer than `limit`
     blocks), builds replay blocks only for the needed tail, and never loads
     identified rows twice.
   - ACP resume path (`pluto-acp`) reuses the paged store path instead of
     double-loading all rows; keep sending replay updates only for emitted rows.

### Slice 3 — Token-driven trigger, summary quality, and anti-storm policy

1. **Trigger on real prompt tokens.**
   - Runner records `last_main_prompt_tokens: (model_id, u64)` on main-request
     usage and persists/restores it (or derives from latest `'main'` row in
     `usage_events` on startup). Cleared on model switch when `model_id` differs.
   - Trigger compaction when:
     `last_main_input_tokens + estimate_tokens(new uncovered tail since last main request) >= trigger_tokens`
     where `trigger_tokens` = `context_limit_tokens` (window − output reserve −
     safety) scaled by internal `COMPACTION_TOKEN_THRESHOLD_PERCENT` (start at
     75%, not lower — headroom is needed only for tail growth before next
     request). Estimate added tail tokens using byte length / calibrated-or-prior
     ratio of *just the new tail rows*, not the whole history.
   - Fallback when no usage is available for the current model: existing 70% byte
     threshold. Hard assembly budget (`trim_history`) remains unchanged as backstop.
2. **Pre-flight effectiveness projection.**
   Before emitting `CompactionStarted` or spending a model call, compute:
   `projected_after_bytes = pinned_bytes + projected_summary_bytes + retained_tail_bytes`.
   Skip summarization (defer with active-uncovered-growth suppression, log debug,
   expose `next_compaction_blocked_reason` in `ContextSnapshot` for `/context`)
   when projected reclaim `< min_reclaim_bytes(budget)` or projected post-size
   stays above trigger level. Never save a checkpoint that would leave active
   context over the compaction trigger immediately.
3. **Bound ineffective loops.**
   Track `consecutive_ineffective` separately from provider/validation failures.
   Ineffective outcomes escalate suppression growth 12.5% → 25% → 50% of budget
   (on active uncovered growth) just like failures, without counting toward
   provider-failure abandonment unless `consecutive_ineffective` itself exceeds
   its own cap (then pause summarization until manual `/compact now` or config
   reset). Effective success resets both counters.
4. **Two-tier pinned user context + structured summary.**
   - Extend pinned covered user prompts in `CompactedHistory` under a hard byte
     ceiling (`PINNED_USER_BUDGET_SHARE = 20%` of history budget): always opening
     task and newest covered user prompt (subject to per-message head+pointer
     treatment if huge), then fill remaining pinned budget with most recent
     covered user prompts, emitted oldest-first and deduped by row id.
   - Update `SUMMARY_SYSTEM_PROMPT` to carry forward verbatim constraints and
     decisions from `Previous context checkpoint` (not paraphrase them anew),
     keeping the existing heading order and `StopReason::EndTurn` validity gate.
   - Scale `SUMMARY_MAX_OUTPUT_TOKENS` modestly with budget (e.g. `min(6_144, max(2_048, budget_tokens / 128))`)
     so large windows are not compressed into 2k tokens at 300:1 ratios, while
     still bounded (`SUMMARY_MAX` stays well below the summary share cap).
   - Add an **overall summarization wall-clock deadline** (e.g. `3 × model_silence_timeout`,
     capped at 180s) around the full `compactor.compact` future in addition to
     per-chunk silence timeouts. Timeout follows the existing timeout fallback
     (trim), not turn cancellation.
5. **Byte-bounded retained tail.**
   Pass `max_tail_bytes` (`budget / 4`) into `checkpoint_boundary` (Slice 2). The
   tail never exceeds the smaller of 12 entries or 25% of budget except when the
   single newest tool-call group alone exceeds it (irreducible group preserved
   intact and trim fallback handles overflow).

6. **Cache-aware trim elision and typed context-overflow recovery.**
   - Trim elision (`elide_oldest_tool_results`): align elision passes so an
     elision run only starts when `total > budget` (already true) and, once it
     runs, elides enough to reach the full chunk target rather than partially
     re-eliding on successive turns. Reuse stable stubs and never rewrite an
     already-stubbed message (already true via `stub.len() >= content.len()`).
     Document that elision is a cache-mutating stage and summarization is
     preferred upstream of it.
   - Add `ProviderError::ContextLengthExceeded` in `pluto-engine/src/providers/mod.rs`
     with `thiserror` message, classified in `providers/openai.rs` only from
     structured error codes (`code == "context_length_exceeded"` or HTTP 413 with
     provider length code). Unclassified 400 stays non-retryable.
   - Runner handling on classified overflow: force emergency reassembly with a
     stepped-down budget (e.g. 80% of current byte budget) and immediate trim
     (plus checkpoint if eligible), and retry the main request **exactly once**.
     A second overflow returns the error to the user.

### Slice 4 — Manual control (`/compact now`, `/compact show`) and compaction UI polish

1. **Command surface.**
   - `/compact` uses `ArgumentSchema::OptionalEnum` with values `now`, `show`,
     `summarize`, `trim`, `off` (descriptions kept short for palette).
   - `DispatchPlan` gains typed `CompactAction::{Now, Show}` alongside `Mode(CompactionMode)`.
     Bare `/compact` opens the command palette filtered to `/compact` subcommands
     (consistent with existing enum palette behavior; verify in UI test).
2. **Engine manual compaction path.**
   - Runner handles `AgentInput::CompactNow { cancel_token, reply }` on the actor
     only when session state is Idle; otherwise replies `Busy`.
   - Reuses the checkpoint construction/validation/persistence/invalidation core
     of `attempt_compaction` (extract shared helper; do not fork the algorithm),
     bypassing the 70%/75% soft threshold and retry suppression (user explicitly
     asked), while still requiring a valid tool-group boundary that advances
     past the active checkpoint and passing summary validation.
   - When no prompt turn is active, budget reservation uses a dedicated auxiliary
     allowance so manual compaction does not fail due to an unrelated prior
     turn's exhausted budget. It still records `usage_events` (`kind = 'summary'`)
     and emits `ContextCompacting` / `ContextCompacted` so existing UI event
     handling works unchanged.
   - `Esc` during an idle manual compaction triggers `CancelCompactNow` → cancels
     only `cancel_token`; returns `Cancelled` outcome; no main request follows.
3. **`/compact show` and UI consistency.**
   - `/compact show` renders the active checkpoint content, row boundary, and
     covered entry count into the transcript as a reviewable block (read-only;
     no DB write). Reports "No active checkpoint" when none exists.
   - State band spinner label switches to `Compacting context…` (with elapsed
     seconds from turn clock or compaction start timestamp) while
     `context_state().is_compacting()`, overriding generic `Working`/`Waiting for
     model`, without breaking cancellation precedence in `state_band.rs`.
   - Receipt line includes reclaimed KB and covered entries (and effective flag
     from Slice 1); for manual compaction started from idle, also report tokens
     before/after when known.

## 7. Configuration

Keep `ContextConfig` minimal initially (`pluto-engine/src/config.rs:186-190`):

- `compaction: CompactionMode` (unchanged, default `summarize`).
- Optional `compaction_threshold_percent: Option<u32>` (validated range 40..=90
  at config load; `None` = internal default token trigger). Only add this in
  Slice 3 if live testing shows users need to tune trigger aggressiveness.
  Unknown/invalid values return typed config errors; no silent fallback.
- `keep_recent_*`, `summary_max_output_tokens`, `pin_user_messages`, and
  `min_reclaim_percent` remain internal constants until benchmarks or real
  sessions demonstrate they must vary.

## 8. Verification and benchmarks

### Mutation-verified tests (`AGENTS.md` rules)

Every defect test must be run against the reintroduced defect and observed to fail.

1. **Stage-2 drop invalidation (through the runner):**
   Build history whose tool content is tiny relative to reasoning bytes so stage 1
   elision cannot reach target and stage 2 `history.drain` drops a `read_file`
   result. Then issue `read_file` for the same path through the runner and assert
   fresh file bytes are returned, never `"unchanged since this session last read
   it"`. Mutation: remove dropped IDs from `invalidated_calls` and confirm failure.
2. **`thinking_session` stability across compaction and restart:**
   Seed reasoning-bearing assistant turns, compact so none remain in the tail and
   tail assistant turns have `reasoning: None`, assert wire payload still contains
   `reasoning_content` keys on assistant messages and pre/post retained assistant
   serialization is byte-identical. Drop store and reopen SQLite, reassemble, and
   assert the same.
3. **SQL pin parity and tool-group integrity:**
   Cases: zero user messages; single user message; two covered users with no tail
   user; covered users plus a user in tail (assert newest covered user is NOT
   pinned); duplicate boundary tie; partial boundary at tool group. Compare
   `load_compacted` output byte-for-byte with expected pinned+summary+tail assembly.
4. **No summary in own tail / only one active summary:** compact twice, assert one
   checkpoint in messages and latest boundary wins.
5. **Retry suppression on active uncovered growth (not archive bytes):**
   Simulate repeated ineffective outcomes with growing covered archive and fixed
   active size; assert attempts back off rather than retrying every 12.5% of
   lifetime archive growth. Restart runner and assert suppression survives.
6. **Trigger on `input_tokens` with byte fallback:** feed `StreamUsage` whose
   `input_tokens` exceeds token threshold while `active_bytes` is below 70% byte
   threshold (dense tokenization case); assert compaction triggers. Model switch
   clears stored token count and falls back to byte threshold until new usage.
7. **Projection guard:** history whose tail alone prevents `min_reclaim` never
   calls the provider summarizer (`mock_llm` request count assertion).
8. **`ContextLengthExceeded` retry once:** mock provider returns coded context
   length 400 → runner reassembles smaller and succeeds; second coded 400 → turn
   fails, exactly two main requests issued. Unclassified 400 → zero retries.
9. **Resume and usage restoration:** run main + summary calls, close and reopen
   `History` and UI session, assert restored `TokenMeter` totals and last-request
   cached/uncached values, with child totals neither dropped nor double-added.
   Resume by ID emits no `list_sessions` query (verify via SQL query counter or
   store spy seam).
10. **Manual `/compact now` boundaries:** idle run bypasses soft threshold and
    produces checkpoint; busy run returns `Busy` and issues zero summary calls;
    `Esc` during idle manual compaction cancels compaction and issues zero further
    model requests; `/compact show` mutates no rows.

### Benchmarks and metrics

- Criterion benchmark (or timing test target under `pluto-engine/benches/`) for
  `load_compacted`, `checkpoint_boundary`, `trim_history`, and initial replay with
  **fixed active context** and durable archive sizes of 10k, 100k, and 1M rows
  (including pathological 1:500 user:tool row ratio).
  Acceptance: `load_compacted` and initial replay wall time grow sub-linearly with
  archive size (flat within measurement noise between 100k and 1M when tail size
  is constant).
- Instrument and log `load_compacted` duration and materialized row count once
  per prompt turn (debug level), plus compaction duration, before/after active
  tokens, and post-compaction main-request cache hit ratio.
- Manual smoke on a real session via `pluto run` in Rex (as used for this plan's
  review) to verify cache hit ratio stays high across ordinary tool steps.

### Gates

- `cargo test --workspace` (never `-p pluto-engine` alone for serialization logic:
  `serde_json/preserve_order` feature unification trap) and `cargo fmt --check`.
- `cargo clippy --workspace --all-targets --features bench -- -D warnings` (or the
  repo's `cargo xtask` lint gate) clean.
- `pluto-cli` UI gates (per `pluto-cli/AGENTS.md`):
  `cargo test -p pluto-cli`, `PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants`,
  `cargo test -p pluto-cli --test mock_headless`, `cargo check -p pluto-cli --all-targets --features bench`.
- Real-terminal tmux gate for `/compact` palette/now/show, state-band compaction
  label, and status meter changes (including existing `tmux_interrupts` to guard
  `Esc` semantics). Update `xtask` test lists if adding any new `tests/*.rs` target
  (prefer extending existing targets so `CLI_TERMINAL_TESTS` invariants stay green).

## 9. Explicitly deferred or rejected

- **`Esc → trim-and-continue` during auto-compaction:** rejected. Esc must stop
  model spend. Explicit non-Esc "skip summary" control may be revisited later.
- **`/compact edit` and `sessions.active_checkpoint_id` undo pointer:** deferred.
  Revisit only after Slice 3 summary quality is validated. When designed:
  transactional pointer updates with summary insert, `NULL` → latest fallback,
  typed error on missing target row, recompute of covered-entry counts, and tests
  for compaction-after-undo boundary advancement.
- **Idle/background pre-compaction of summaries:** deferred. Wasted summary spend
  on abandoned/steered tasks and cache TTL expiry; evaluate only after Phases 1–4.
- **Single-field `reasoning` or `reasoning_content` wire removal:** deferred to a
  per-model typed capability with proof on that model. Not a billed-token lever.
- **Anthropic `cache_control` / OpenAI `prompt_cache_key` breakpoints:** deferred.
  Valuable for Anthropic-via-OpenRouter and session pinning, but secondary to
  stabilizing implicit prefix caching on the primary path. When added, belongs in
  provider adapter behind a typed capability, not ad-hoc `extra_body` strings.
- **Subagent continuation context redesign:** out of scope except making
  `partial_assistant_text` SQL-bounded in Slice 2. `continue_from` history policy
  belongs to subagent lifecycle work.
