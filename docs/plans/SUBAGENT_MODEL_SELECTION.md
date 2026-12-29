# Per-call subagent model selection

## Status

**Reviewed and ready for implementation.** This companion plan defines model
selection behavior and its verification gates. It is independent of the MCP
runtime lifecycle, though it shares the main plan's tool-filtering contract.
No code has been implemented yet.

## Problem and verified current behavior

Models are already discovered from providers and `~/.pluto/models.toml` and merged
by `EngineConfig::model_descriptors_with`. `ModelDescriptor` (`config.rs:278`)
carries `id` (catalog key), `provider` (endpoint ID), `wire_model`, `display_name`,
`capabilities`, `support_efforts`, `max_context_size`, and `tool_support`
(`CapabilityEvidence`: `Supported`, `Unsupported`, or `Unknown`, `config.rs:265`).

Persistence and events already carry per-child model fields:

- `subagents.model TEXT NOT NULL` (`migrations/00000000000005_subagents.sql:13`).
- `SubagentEvent::Spawned { model, .. }` (`tools/subagent.rs:144-149`).
- Supervisor records `resolved.selection().model` into both (`supervisor.rs:1095, 1147`).

Delegation selection gaps and pre-existing defects verified in source:

1. `DelegateTool::schema` (`tools/subagent.rs:1065`) exposes only `agent`, `prompt`,
   `title`, and `continue_from`. `SpawnRequest` and `SpawnTarget`
   (`tools/subagent.rs:553-568`) carry no model field.
2. `RuntimeChildFactory::resolve` (`runtime.rs:323`) hardcodes
   `AgentSelection::new(name, root.selection().model)`.
3. **Pinned-model divergence already exists today (B7):**
   `AgentCatalog::resolve(name, model)` (`agent/catalog.rs:175-183`) copies
   `model` into `spec.provider` only when `spec.provider` is empty; unpinned means
   `provider: String::new()` (`spec.rs:256-259, 272-275`) — there is **no**
   placeholder string. `resolve_with_snapshot` returns `selection` unchanged
   (`selection.rs:333-357`). Consequently, requests use `spec.provider_id()`
   (the pin `P`), while `spec_resolver` sizes the window from
   `models.get(&selection.model)` (`runtime.rs:1043-1051`, which is root model
   `R`) and `subagents.model` / `Spawned.model` record `R`.
4. `spec_resolver` gives `configured_tokens` (`[ui] context_limit`) priority over
   catalog `max_context_size` (`runtime.rs:1044-1051`; `ModelContext` doc at
   `runtime.rs:1084-1094`).
5. `child_runtime_snapshot` (`agent/runner/subagent.rs:292`, not `runtime.rs:324`)
   copies root's `reasoning_effort` (`runner/subagent.rs:302-307`), which
   `start_one_run` applies to the child (`runtime.rs:371`).
6. Continuation drops the previous child's model: `SpawnTarget::Continue` sets
   `agent_name = source.agent` (`supervisor.rs:3333-3345`) and calls
   `self.inner.factory.resolve(&agent_name)` (`supervisor.rs:3399-3402`).
7. `build_headless` constructs exactly one `OpenAiCompatibleProvider` for root's
   model (`runtime.rs:650-663`) and an empty-model `spec_resolver`
   (`runtime.rs:729-734`). `pluto run --model ...` with direct flags sets
   `direct_runtime = true` and `catalog_id = None` (`headless.rs:1574-1622`),
   dropping `extra_body` and catalog context sizing.

## Design

### 1. Scope: where per-call `model` is available in v1

`delegate.model` is available **only in runtimes built by `runtime::build`** (TUI
and ACP sessions, which build the full multi-endpoint registry via
`providers::build_registry`).

In `build_headless` (`pluto run`) v1:
- Omit `"model"` from `delegate`'s JSON schema (build the schema without that
  property when `DelegateTool` is constructed with headless mode).
- Reject a crafted tool call carrying `"model"` with a typed
  `ModelOverrideUnsupportedInHeadless` error. Do not fall back silently to root
  model and do not report `UnknownModel` for a model that actually exists.
- Continuations still pass and preserve `source.model` through the same code
  path (in headless `source.model` is root's single registered model), and B7
  normalization plus pin rules apply identically so code paths do not diverge.

`build_headless` also gets shared `ProviderSnapshot.models` consistency
improvements below, but v1 does **not** make `build_headless` register multiple
endpoint providers via `build_registry` (that would change `pluto run` startup
cost, upfront credential loading, and hermetic mock behavior).

### 2. `delegate` schema and request plumbing

- Add `pub model: Option<String>` to `SpawnRequest` (leave `SpawnTarget` as
  `Agent(String) | Continue(SubagentId)`). Manual `Debug` on `SpawnRequest`
  (`tools/subagent.rs:568`) MUST include `model` (catalog IDs are non-secret).
- Update every `SpawnRequest { .. }` literal explicitly (production and tests,
  including `supervisor.rs` around lines 5705 and 6615 and
  `tools/subagent.rs` tests). Do not add `..Default::default()` to literals so
  the compiler catches every missed constructor.
- Pass `model` through `DelegateTool::execute` -> `SubagentHost::spawn` ->
  supervisor spawn validation -> `ChildRunnerFactory` resolution. Update
  `register_tools` (`tools/subagent.rs:979-996`) and its call site
  (`runtime.rs:852`) to pass headless-capability mode and model shortlist source.
- Schema for `model` (present only when overrides are supported):
  - `"type": "string"`, `"maxLength": 256`.
  - Description states the rule: exact model catalog ID; agent model pin wins;
    passing a conflicting `model` returns an error; omit to use pin or current
    model; omit with `continue_from`. Include at most a bounded shortlist of
    the current root model plus up to 10 configured favorites within 2 KiB.
  - Do **not** emit an `"enum"` of all catalog models (catalogs can have
    thousands of IDs, inflating tool schemas on every request).
- `oneOf` rules: inside the `continue_from` branch add
  `{"not": {"required": ["model"]}}`. Runtime also returns the existing
  `InvalidContinuationRequest` if both `model` and `continue_from` arrive
  despite schema validation.

### 3. Model roster in tool schema (M19)

- Add `#[serde(default)] pub delegation: DelegationConfig` to `EngineConfig`
  (`config.rs:61-100`) with `#[serde(default)] pub favorite_models: Vec<String>`
  (cap input validation at 32 entries; `EngineConfig` has no
  `deny_unknown_fields`, so adding the field is required or `[delegation]`
  would be silently ignored). Document in `docs/CONFIGURATION.md` and add config
  parse tests.
- Choose ONE mechanism, no static/precomputed split: `DelegateTool` holds an
  `Arc<dyn ModelRoster>` with synchronous methods `current_model_id() -> String`
  and `favorite_model_ids() -> Vec<String>` (capped at 10).
  `RootModelRoster` reads the live root selection model at `schema()` time via
  a runner accessor (bounded non-async lock read, no `await` in `schema()`).
- `DelegateTool::schema()` IS called on every model request today because
  `tasks.rs:78-80` calls `this.tools.schemas_matching(...)` per request. Reading
  live root model there keeps "current model" accurate after `/model` switches
  without changing `AgentRunner.tools` registry membership. Favorites are the
  static configured list; description labels them as configured examples and
  does not assert they are connected.
- Bound description bytes with the existing `bounded_json_text` pattern and a
  fixed 2 KiB cap.

### 4. Pin-first precedence and typed conflicts

Closed target model selection resolved in ONE method on `AgentRunner` (so model
map, registry, spec, and tools come from one generation):

`ChildModelTarget`:
- `Fresh { requested_model: Option<String> }` (only from non-`Continue` spawn)
- `Continuation { recorded_model: String }` (only from `SpawnTarget::Continue`,
  carrying `source.model` from the durable subagent record)

Fresh-spawn rules (in order):
1. Look up agent raw definition in `AgentCatalog`. `catalog.get(name)` returns
   `None` -> existing `UnknownAgent` with available names.
2. Pin = raw spec's model field (`provider`, non-empty string). Unpinned iff
   `pin.is_empty()`.
3. `requested_model` given (trimmed for check; raw empty or whitespace-only or
   byte length > 256 -> `InvalidModel`, never treated as unpinned):
   - If pinned and `requested_model != pin` -> typed
     `ModelPinConflict { agent, pinned: pin, requested: requested_model }`.
     Never override pin and never silently ignore `requested_model`. Message
     tells caller to omit `model` to use pin `P` or pick an unpinned agent.
   - If pinned and `requested_model == pin` -> use `pin`.
   - If unpinned -> use `requested_model` (validated per §6).
4. `requested_model` absent -> `pin` if pinned, else root's current active model
   `root.selection().model`.

### 5. Effective-model normalization (B7 fix)

After choosing target model `T` and resolving `AgentSpec` via
`catalog.resolve(agent_name, &T)`:
- Construct selection as `AgentSelection::new(agent_name, spec.provider_id().to_string())`
  (or set `selection.model = spec.provider_id().to_string()` immediately after
  `resolve`), before `spec_resolver` sizing and before constructing `Active`.
- Assert / test that `selection.model == spec.provider_id()` for every child.
- Because `spec_resolver` (`runtime.rs:1044-1051`) sizes `window` and `output`
  from `models.get(&selection.model)`, this one normalization fixes all three:
  request provider/model (`spec.provider_id()`), context window sizing, and
  `subagents.model` / `Spawned.model` (supervisor already persists
  `resolved.selection().model` at `supervisor.rs:1095, 1147`).
- Historical caveat: `subagents` rows written before this fix may store root
  model `R` for a pinned child that ran on `P`. Do not migrate or rewrite old
  rows silently; continuation on such a row uses recorded `R` and applies the
  continuation pin-conflict check below (which may reject explicitly).

### 6. Continuation model preservation and pin conflicts

In `supervisor.rs` around lines 3333-3402:
- For `SpawnTarget::Continue`, take `source.model` from the source record and pass
  `ChildModelTarget::Continuation { recorded_model: source.model }` into child
  resolution (alongside the existing `agent_name` / continuation bookkeeping).
- Continuation model rules:
  1. Load agent's current raw spec from catalog. If it is now pinned to `P`
     (`!P.is_empty()`) and `P != recorded_model` -> fail explicitly with typed
     `ContinuationModelPinConflict { agent, recorded_model, current_pin: P }`.
     Do **not** bypass the pin by running on `recorded_model`, and do **not**
     switch the continued conversation to `P`. No child is spawned.
  2. If unpinned or `P == recorded_model` -> target model is `recorded_model`.
  3. Validate `recorded_model` against current provider registry (§7): if its
     provider instance is no longer registered after reload, fail with typed
     `ModelUnavailable` — never fall back to root's active model.
- Fresh spawns pass `ChildModelTarget::Fresh { requested_model: request.model }`.

### 7. Snapshot-consistent validation (M16, M17)

No separate cached `BTreeMap<String, ModelDescriptor>` in `RuntimeChildFactory`:

- Add `pub(super) models: BTreeMap<String, ModelDescriptor>` to `ProviderSnapshot`
  (`agent/runner/selection.rs:52-56`). Populate it wherever `ProviderSnapshot` is
  constructed (`selection.rs` initial snapshot and `reload_providers` at
  `selection.rs:66-83`, whose signature gains `models` — callers in
  `pluto-cli/src/runtime/reload.rs:106-139` already hold the fresh `models` map
  used to build the new resolver; update all call sites explicitly).
- Define `#[derive(Clone, Debug, PartialEq, Eq)] pub enum ChildModelTarget` in
  `agent/child.rs` (engine domain, not tool wire module) with `Fresh { requested_model: Option<String> }`
  and `Continuation { recorded_model: String }`. Extend `ChildRunnerFactory::resolve`
  signature to:
  `fn resolve(&self, name: &str, target: ChildModelTarget) -> Result<ResolvedChildAgent, ChildRunnerError>`.
  Update trait object implementors (`RuntimeChildFactory` and all test fakes —
  grep for `impl ChildRunnerFactory for`).
- Put validation and `child_runtime_snapshot` construction together on
  `AgentRunner` so one read of `self.providers` (`ProviderSnapshot`) supplies
  `models`, `resolver`/`catalog`, `registry`, and the same generation later
  cloned into `ChildRuntimeSnapshot.providers`. Never validate against map A
  and then resolve against snapshot B.

Validation rules against that one snapshot, matched exhaustively (never "let
unknown capability try the provider"):
1. If fresh headless override (`model` passed while headless override disabled)
   -> `ModelOverrideUnsupportedInHeadless` before catalog lookup.
2. Fresh requested target model `T` (or `recorded_model` on continuation) not a
   key in `snapshot.models` -> `UnknownModel` with suggestions from
   `snapshot.models` (§8). v1 accepts exact keys of `snapshot.models` — the
   catalog IDs produced by `model_descriptors_with` and used by the model picker
   and `AgentCatalog::resolve` (build_registry registers those catalog IDs per
   `providers/mod.rs:1369-1430`). Document accepted format in tool description.
   Continuation recorded models from pre-fix rows that are bare provider keys
   fail `UnknownModel` (with close catalog-key suggestions) rather than
   guessing; user can retry continuation after choosing valid model path.
3. Descriptor exists in `snapshot.models` with `!descriptor.is_agent_eligible()`
   (`config.rs:338-340`, i.e. `tool_support != CapabilityEvidence::Supported`,
   covering both `Unsupported` and `Unknown`) -> `ModelIneligible { model,
   tool_support }` explaining `is_agent_eligible()` requires `Supported`
   tool-use evidence. Registry builders skip ineligible descriptors by design
   (`providers/mod.rs:937, 1334`), so these never have a catalog provider
   instance and MUST NOT be described as "endpoint failed to build".
4. Resolve `spec` and normalize `selection.model = spec.provider_id()` (§5).
   Then check `snapshot.registry.get(spec.provider_id())`:
   - Missing -> check root's build `ProviderFailure` list (or headless build
     failures) for the endpoint behind `descriptor.provider`; return
     `ModelUnavailable { model, endpoint, detail }` with redacted detail (or
     "provider instance not registered" when not a build failure — e.g. bare
     endpoint key case `providers/mod.rs:1320-1331`). Never return `UnknownModel`
     for a known catalog entry.
5. Non-empty child tools gate: compute whether the child will expose at least one
   tool using the shared `child_tools` result (`runtime.rs:450-472`), which
   excludes subagent tools and applies the child's authored tool filter. Do not
   duplicate filter logic in model selection. If the main plan later adds
   structured MCP server identity matching, `child_tools` remains the single
   integration point and this model-selection check consumes its result.
   If non-empty and resolved
   `tool_support != CapabilityEvidence::Supported`, reject `ModelDoesNotSupportTools`
   (redundant with `is_agent_eligible` for catalog entries, but guards bare
   provider registrations or future eligibility changes explicitly).

### 8. Suggestion rules (m5)

For `UnknownModel { requested, suggestions }`:
- Only return catalog map keys (`snapshot.models` keys, equal to
  `ModelDescriptor.id`) in `suggestions`. Never return `wire_model` or
  `display_name` strings as suggested retry values, or retry will fail exact-ID
  lookup again. Match query against lowercased `id`, `wire_model`, and
  `display_name`; prefix matches rank 0, substring matches on `id`/`wire_model`
  rank 1, substring matches on `display_name` rank 2. If `requested` itself
  matches nothing, return an empty `suggestions` list — never pad with
  unrelated models.
- Sort by `(match_rank, id)` explicitly before taking up to 5 so results do not
  depend on map type (`BTreeMap` today, still deterministic by construction).
- Format error message to fit `MAX_FAILURE_MESSAGE_BYTES = 512`
  (`tools/subagent.rs:40`): echo at most 64 bytes of `requested` (UTF-8 char
  boundary), then append full suggestion IDs one by one in sorted order while
  the rendered message stays under the 512-byte budget. Never truncate an
  individual suggestion ID mid-string, and guarantee at least the first
  suggestion is included whole. No fuzzy auto-pick — suggestions are only
  returned for the model to choose an exact ID on its next turn.

### 9. Context window, reasoning effort, and shared budgets

- Window sizing stays in `spec_resolver` (`runtime.rs:1044-1051`) once
  `selection.model` is normalized (§5). Precedence stays:
  `ui.context_limit` (`configured_tokens`) > child catalog `max_context_size` >
  fallback `fallback_tokens`. Do not change global `ModelContext` precedence in
  this feature. Tests of child-vs-root window differences MUST pass
  `context_limit = None`; a separate test with `context_limit = Some(N)` asserts
  the configured cap wins for both root and child (documented behavior, and
  includes a small-cap test verifying explicit budgets bound history — see below).
- Child context budget type: `sized_agent` in `spec_resolver` already derives
  `ResolvedHistoryBudget` and `max_history_bytes` from that resolved window.
  After B7 normalization, `child_runtime_snapshot` uses the resolved child spec
  for `max_history_bytes()` / `resolved_history_budget()` rather than root's
  cached values (verify `ChildRuntimeSnapshot` consumers and
  `AgentRunner` child construction at `runtime.rs:359-370` read spec budget —
  note `AgentRunner::new` receives `child_spec` which carries the sized budget
  from `sized_agent`).
- Also share main plan's pre-flight estimated-overhead check (bytes / 3-byte
  token estimate, `BYTES_PER_TOKEN = 3` in `context.rs:274`) on child requests:
  explicit `max_history_bytes` bounds history but does not by itself subtract
  system/tool-schema/plan overhead from the model window. Child runner
  requests must run the same estimate check against child window before
  dispatch and fail closed with a typed configuration error rather than sending
  an estimated over-window request. (Details in main plan context-budget
  section; companion tests include an explicit-budget child overflow case.)
- Reasoning effort (M18): stop copying root `reasoning_effort` blindly in
  `child_runtime_snapshot` (`runner/subagent.rs:302-307`). Reuse root's exact
  policy by extracting pure helper
  `model_default_reasoning_effort(configured_default: Option<ReasoningEffort>, model: &ModelDescriptor) -> Option<ReasoningEffort>`
  from `default_reasoning_effort` (`runtime.rs:1113-1145`):
  - `thinking` = model has `ModelCapability::Thinking` or `AlwaysThinking`, or
    `support_efforts` non-empty; if `!thinking` return `None`.
  - `supported` = `ReasoningEffort::ALL` if `support_efforts` is empty else
    `support_efforts.as_slice()` (so thinking-capable models with unenumerated
    efforts still follow existing root behavior).
  - Return `configured_default` if in `supported`, else `High` if in
    `supported`, else `supported.first().copied()`.
  Store `configured_default_reasoning_effort: Option<ReasoningEffort>` on
  `AgentRunner` (set from `EngineConfig.default_reasoning_effort` at build) so
  `child_runtime_snapshot` calls the helper with `snapshot.models.get(&selection.model)`
  (when present; `None` otherwise). Root's `default_reasoning_effort`
  (`runtime.rs:1113`) delegates to the same helper so policy cannot drift.
  `ChildRuntimeSnapshot.reasoning_effort` gets the computed child value, which
  `start_one_run` applies via `runner.set_reasoning_effort` (`runtime.rs:371`).

### 10. Rename `AgentSpec.provider` -> `model` (serde alias `provider`)

- `AgentSpec` (`agent/spec.rs:176`, derives `Serialize, Deserialize`): rename
  field to `pub model: String` with `#[serde(alias = "provider")]` and **no**
  `serde(default)` — `provider` is currently required in TOML `[[agents]]`, so
  preserving required semantics avoids silently turning missing key into an
  unpinned empty string. On serialization only `model` is emitted.
- In `agent/markdown.rs` frontmatter (single field): rename `provider: Option<String>`
  to `#[serde(default, alias = "provider")] model: Option<String>`.
- Serde `alias` rejects supplying BOTH `model` and `provider` in the same table
  with a duplicate-field error (desired fail-closed behavior). Test canonical
  `model`, legacy `provider`, and duplicate-both rejection for both TOML
  `[[agents]]` and Markdown frontmatter.
- Built-in unpinned representation stays `model: String::new()` in
  `AgentSpec::build()` and `AgentSpec::plan()` (`spec.rs:256-259, 272-275`);
  `AgentCatalog::resolve` (`catalog.rs:175-183`) checks `spec.model.is_empty()`
  (unpinned) and `resolve_agent` (`agent/resolve.rs:40-44`) sets
  `spec.model` for reserved built-ins from `built_in_provider` parameter
  (parameter is really a model catalog ID; rename parameter local name for
  clarity without changing public call contract silently — update all callers
  via compiler).
- Update all `AgentSpec { ... }` struct literals explicitly without
  `..Default` (`grep -rn "AgentSpec {"` across workspace; known sites include
  `pluto-cli/src/runtime/effects.rs:982`, `event_loop.rs:1403, 1553`,
  `reload.rs:152`, `session.rs:403`, plus engine tests).
- Update docs (`docs/AGENTS_AUTHORING.md`, `docs/ARCHITECTURE.md`,
  `docs/CONFIGURATION.md`) so `model` is canonical and `provider` documented as
  deprecated alias, clarifying that this value is a **model catalog ID**, not an
  endpoint name. Keep `Agent::provider_id()` method name unchanged in v1 to
  bound churn (its contract is the `LlmProviderRegistry` key, which equals the
  model catalog entry ID — add doc comment stating that exact fact).

### 11. Error taxonomy and mapping (no opaque flattening)

Add typed `AgentError` / `ChildRunnerError` variants (engine `thiserror` enums;
`Tool` boundary still maps to tool error string per `ToolError` rules):
- `InvalidModel { reason: &'static str }` (empty/whitespace or > 256 bytes)
- `UnknownModel { requested: String, suggestions: Vec<String> }`
- `ModelPinConflict { agent: String, pinned: String, requested: String }`
- `ContinuationModelPinConflict { agent: String, recorded_model: String, current_pin: String }`
- `ModelIneligible { model: String, tool_support: CapabilityEvidence }`
- `ModelDoesNotSupportTools { model: String }`
- `ModelUnavailable { model: String, endpoint: String, detail: String }` (`detail`
  redacted and bounded, no secrets)
- `ModelOverrideUnsupportedInHeadless`

Plumbing and display:
- Map `AgentError` <-> `ChildRunnerError` and into `SubagentError` explicitly at
  `runtime.rs:80-98` (`ChildRunnerError` conversion) and `supervisor.rs:4504-4512`
  (`spawn_error`), updating every exhaustive `match` on those enums (`_` arms
  forbidden per AGENTS.md — check existing catch-all arms on `ChildRunnerError`
  and remove if present).
- Give each model-selection failure kind its own `SubagentError` variant and
  stable distinct `code()` string so callers can distinguish pin conflict,
  continuation pin conflict, unknown model, ineligible model, unavailable
  provider, invalid input, and headless unsupported. Render bounded `message`
  strings containing remediation text and full suggestion IDs (formatted per
  §8 so truncation at `MAX_FAILURE_MESSAGE_BYTES = 512` cannot cut IDs in
  half). Also update `is_...` / classification helpers or UI switches matching
  on `SubagentError` exhaustively (`grep` for matches on `SubagentError`).
- `DelegateTool::execute` turns `SubagentError` into the existing tool failure
  JSON (`code`, `message` — check existing `SubagentFailure` serialization at
  `tools/subagent.rs:897-905`) so model receives actionable `code` + `message`.

### 12. `SubagentSnapshot` left unchanged in v1

Do **not** add `model` to `SubagentSnapshot` in v1. It has manual `Debug` and
manual JSON/length encoding (`snapshot_value` and `snapshot_encoded_len` at
`tools/subagent.rs:1741-1760`, `MAX_STATUS_ENTRY_BYTES = 1024`), so adding a
field touches wire budget tests and every snapshot literal. Per-child model is
already persisted in `subagents.model` and emitted in
`SubagentEvent::Spawned.model` (now accurate after B7 normalization), which TUI
subagent UI already consumes or can consume without touching snapshot wire
encoding. Surface model in `subagent_status` snapshots only in a follow-up if
needed, updating `Debug`, `snapshot_value`, `snapshot_encoded_len`, fixed
overhead bytes, and all constructors together.

## 13. Tests and gates

Gates (`AGENTS.md`):
- `cargo test --workspace` and `cargo fmt --check` clean. Also run
  `cargo check --workspace --all-targets` and
  `cargo check -p pluto-cli --all-targets --features bench` (m6).
- Never rely on `serde_json` map iteration order; suggestion ordering sorts by
  `(match_rank, id)` explicitly and passes under both `-p pluto-engine` and
  `--workspace` (`preserve_order` feature unification rule).

Mutation-verified tests (reintroduce defect, confirm failure, restore):

1. **B7 normalization / window / persistence:** root on model `R`, custom agent
   pinned to `P`, `context_limit = None`, mock servers A (`R`) and B (`P`).
   Drive `delegate` tool through supervisor spawn. Assert child HTTP request
   `"model"` body is `P`, `subagents.model` in SQLite is `P`, `Spawned.model` is
   `P`, and child `max_history_bytes` is sized from `P`'s window, not `R`'s.
   Mutate by omitting `selection.model = spec.provider_id()` normalization and
   confirm this fails (it fails on today's code before the fix too).
2. **Pin conflict on fresh spawn:** agent pinned to `P`, call `delegate` with
   `model = "Q"` (`Q` valid catalog ID on second provider). Assert
   `ModelPinConflict` tool failure with specific `code()`, and mock provider
   receives zero requests (neither `P` nor `Q` ran). Also assert `model == P`
   succeeds. Mutate pin check to allow override -> test fails.
3. **Precedence defaults:** unpinned agent with `model = X` runs `X`; unpinned
   agent without `model` runs root's current model after a root model switch
   from `R1` to `R2` (tests `RootModelRoster` shortlist freshness too: schema
   description after switch names `R2`, not `R1`).
4. **Continuation preservation and conflict:** spawn unpinned child with
   override `X`, then `continue_from` with no `model` -> second child sends HTTP
   `model` == `X` and new `subagents.model` == `X`. Then change agent's pin to
   `Y` (`Y != X`) and call `continue_from` again -> typed
   `ContinuationModelPinConflict`, neither `X` nor `Y` HTTP call made. Mutate
   `supervisor.rs` Continue branch to drop `recorded_model` -> preservation test
   fails. Schema `oneOf` unit test and runtime test both assert `model` +
   `continue_from` rejected.
5. **Reload generation consistency and continuation after model removal:**
   (a) Reload providers with model `X` removed from config and `models` map so
   `snapshot.models` no longer contains `X`: continuation on recorded `X`
   returns `UnknownModel` and makes zero HTTP calls. (b) `X` still in
   `snapshot.models` but its provider instance absent from `snapshot.registry`:
   continuation returns `ModelUnavailable` and makes zero HTTP calls. Unit test
   also asserts `ProviderSnapshot.models` and `ProviderSnapshot.registry` swap
   together in one generation on reload.
6. **Headless scope:** `build_headless` `delegate` schema JSON has no `"model"`
   in `properties` and its `oneOf` does not reference `"model"`; crafted
   `delegate` call with `"model": "anything"` returns
   `ModelOverrideUnsupportedInHeadless` and spawns no child. Plain headless
   child delegation still runs on root model and records it accurately.
7. **Eligibility and errors:** catalog model with `tool_support = Unknown` and
   another with `Unsupported` return `ModelIneligible` (never
   `ModelUnavailable` or `UnknownModel`); eligible descriptor whose endpoint
   failed to build returns `ModelUnavailable` with redacted `detail` (test
   sentinel secret absent from formatted message and `Debug`).
8. **Suggestions:** deterministic `(match_rank, id)` order from shuffled
   candidate order, only keys of `snapshot.models`, cap 5, none when no match;
   512-byte message test with 5 long (~110-byte) catalog IDs and 200-byte
   `requested` asserts every emitted suggestion ID is a complete valid catalog
   key and no partial ID appears at the end. Input `""`, `"  "`, and 257-byte
   `model` return `InvalidModel`.
9. **Reasoning effort:** root on model with `High` effort delegates to child
   model with `support_efforts = [Low]` -> child provider request has effort
   `Low` (not `High`); child model without thinking capabilities and empty
   `support_efforts` -> `None`. Child `support_efforts` empty but `Thinking`
   capability set -> follows shared `ReasoningEffort::ALL` policy.
10. **Window budget:** with `context_limit = None`, root 1M window / child 32k
    window produce child `max_history_bytes` sized to 32k. With
    `context_limit = Some(16_000)`, both use 16k. Explicit child
    `max_history_bytes` larger than estimated available window minus overhead
    fails closed before provider request.
11. **Serde alias and literals:** `AgentSpec` TOML with `model` works, legacy
    `provider` works, both together fail; markdown frontmatter same three
    cases. `SpawnRequest` `Debug` includes `model`. `cargo check` with no added
    `..Default` proves all struct literals updated.

## 14. Resolved decisions and implementation gates

1. **Historical continuation rows:** rows written before effective-model
   normalization may record the root model instead of a pinned child's actual
   model. Treat the persisted model as authoritative and fail closed with
   `ContinuationModelPinConflict` when it conflicts with the current pin.
   Do not infer a model from assistant turn metadata or silently rewrite old
   rows. Explain that the user can start a new child with the desired model.
2. **Tool filtering:** model eligibility consumes the filtered tool set returned
   by the shared `child_tools` path. It does not add a dependency on MCP's
   structured server identity changes. If those changes land later,
   `child_tools` owns the integration.
3. **Failure codes:** retain distinct stable failure codes for the eight
   typed model-selection failures. Keep `SubagentFailure`'s `{code, message}`
   wire shape and do not add a second reason field.
