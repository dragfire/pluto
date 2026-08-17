# Custom Agents: engine module, catalog, and live hot-swap

## Status

**Implemented.** All six phases landed. Two plan claims turned out to be wrong and are
corrected here rather than left standing:

- The dhat (`benches/allocations.rs`) and iai-callgrind (`benches/instructions.rs`)
  benchmarks **print** their numbers; they assert no budgets, so there was nothing to
  re-baseline. `agent-picker` was added as a measured workload to both `allocations.rs`
  and `renderers.rs`.
- `test_registry()` is seeded with three agents (not left empty like the model catalog),
  because an install with no agents is not a reachable state while an install with no
  `[models]` is. That is what churned the palette goldens.

## Context

The vision for pluto is that users **build their own agents** and run them through any
frontend — TUI, headless (`pluto run`), the ACP server, and the planned DAG
pipeline. Today that is blocked in three places:

1. **No agent module.** `pluto-engine/src/agent.rs` is 2198 lines mixing the agent
   *definition* (`Agent` trait, `AgentSpec`, `ToolFilter`, `resolve_agent`) with the agent
   *runtime* (`AgentRunner`, `run_loop`, tool/LLM task spawning, approval flow). Agent
   definition is frontend-neutral and about to grow a catalog, a loader, and a file format;
   it needs its own home.
2. **No way to define a custom agent outside `config.toml`.** `[[agents]]` forces a
   multi-line system prompt into a TOML string. `docs/plans/done/ACP_FRONTEND_PLAN.md` already
   wants `--agent-file`, and nothing implements it.
3. **Agent switching is a lie.** `Ctrl+T` calls `Screen::toggle_mode()`
   (`pluto-cli/src/ui/model.rs:1284`), which flips a `Mode{Plan,Build}` enum and cements
   "Mode changed to X". **The engine spec is never swapped** — the user believes they
   switched to plan mode while `build`'s full tool allowlist stays live. This is a real
   correctness bug, not just a missing feature.

Separately: `HistoryStore` is engine-owned and belongs there, but the CLI has nowhere to
record CLI-only state (recent models, recent agents, last agent per workspace) — and the
existing preference writer scribbles machine state into the hand-authored `config.toml`.

**Outcome:** custom agents authored as Markdown-with-frontmatter in `~/.pluto/agents/`,
discoverable by every frontend, selectable via `/agent`, cycled with Shift+Tab, applied to
the engine for real, and queued-with-notice when a turn is in flight.

## Decisions made

- Agent files: **Markdown + `+++` TOML frontmatter**, body is the system prompt.
- Store boundary: **split**. `HistoryStore` stays engine-owned; CLI gets its own
  `~/.pluto/state.toml`. No `SessionService` facade, no de-generifying `AgentRunner<H>` —
  out of scope here.
- `build` / `plan` **stay reserved**. Only `--agent-file` may shadow them, with a warn.
- Shift+Tab cycles all agents; `Ctrl+T` and `Mode{Plan,Build}` are removed.
- Mid-turn swap is **queued and announced** (statusline indicator + transcript line).
- Statusline segment `mode` → `agent`, with `"mode"` accepted as a legacy read alias.
- Phase 5 lands as one commit with the full gate green.

## Verified corrections to repo assumptions

Fix these as they are encountered; each is an instance of a trap `AGENTS.md` already names.

- `AGENTS.md` claims proptest gates. **There is no proptest in the workspace** (`grep
  proptest Cargo.lock` → nothing; `ui::regression_seeds` is a plain `#[cfg(test)]` module).
  `PROPTEST_CASES=1024 cargo test` is a no-op. Correct `AGENTS.md` in Phase 6.
- `pluto-cli/src/ui/state.rs:346` `reduce_agent` ends in an `event => …` **catch-all** — new
  `AgentEvent` variants would compile silently. Same for every state arm of
  `transition()` in `agent_fsm.rs` (`_ =>`).
- Two `toml` crates: engine `1.1.2`, CLI `0.8`. The CLI persisters use `toml` 0.8 `Value`,
  which is **not format-preserving** — comments and key order in `config.toml` are already
  lost on every `PersistPreferences`. This is the load-bearing reason MRU state gets its
  own file.
- `pluto-cli/src/ui/model/agent.rs` exists alongside `model.rs` (2018 path convention).
- `Key::BackTab` is produced by `translate_key` (`event_loop.rs:595`) and consumed only in
  `ui/overlay.rs:77` — globally free.

---

## Phase 1 — Engine module split (pure move, no behavior change)

`pluto-engine/src/agent.rs` + `agent_fsm.rs` + `agent_replay.rs` →

```
pluto-engine/src/agent/
  mod.rs        AgentError, Result, From impls, the single re-export surface
  spec.rs       Agent trait, AgentSpec, ToolFilter (+ custom serde), RESERVED_AGENTS,
                DEFAULT_MAX_HISTORY_BYTES, default_max_turns
  protocol.rs   AgentState, LlmPhase, AgentInput, AgentEvent, ToolStatus,
                ApprovalDecision, ApprovalCall, ToolBatchCall
  fsm.rs        transition()                    (was agent_fsm.rs)
  runner.rs     AgentRunner, run_loop, spawn_llm_task, spawn_tool_task, emit
  history.rs    history_budget_bytes/tokens, message_bytes, window trimming
                + the existing agent.rs:1703-2191 test module, moved verbatim
  resolve.rs    resolve_agent()                 (Phase 2 grows this into the catalog)
  replay.rs     was agent_replay.rs, `#[cfg(test)] mod replay;`
```

`mod.rs` re-exports so `pluto_engine::agent::*` is byte-identical for consumers — **no
pluto-cli import breaks**. `lib.rs` drops `mod agent_fsm;`. `history.rs` internals become
`pub(super)`; only `history_budget_bytes`/`history_budget_tokens` are re-exported
(`bootstrap.rs` uses both). `fsm::transition` stays re-exported —
`pluto-engine/tests/agent_fsm_test.rs` reaches it as `pluto_engine::agent::transition`.

**Gate:** `cargo test -p pluto-engine && cargo test -p pluto-cli`, no golden churn.

---

## Phase 2 — Agent catalog and Markdown loader

### File format (`~/.pluto/agents/<name>.md`, and `--agent-file <path>`)

```markdown
+++
name = "reviewer"                 # optional; defaults to the file stem
provider = "openrouter"           # optional; omit to follow the active model
description = "Reviews a diff"    # one-line subtitle in /agent and the picker
tools = ["read_file", "search_files"]
max_turns = 40
max_history_bytes = 200000        # optional; None -> sized from the model window
+++

You are a meticulous code reviewer...
```

Parsing is **hand-rolled, no new dependency** (`agent/markdown.rs`): file must open with a
lone `+++`, next lone `+++` closes it, `toml::from_str` the middle (engine already has
`toml` 1.1.2), trimmed remainder is `system_prompt`. `#[serde(deny_unknown_fields)]` on the
frontmatter struct so a typo'd key is an error, not a silently ignored setting. A `name`
disagreeing with the file stem is allowed but `tracing::warn!`ed.

`provider` being optional is the key change: `AgentCatalog::resolve` substitutes the active
model id for any agent that did not pin one — generalizing today's `RESERVED_AGENTS`-only
substitution to every agent. **This is what makes agent-swap and model-swap orthogonal**,
and Phase 3 depends on it.

### Types (`pluto-engine/src/agent/catalog.rs`)

```rust
pub enum AgentSource { BuiltIn, Config, Markdown(PathBuf), File(PathBuf) }  // + Display

pub struct AgentDefinition { /* private */ }
impl AgentDefinition {
    pub fn spec(&self) -> &AgentSpec;
    pub fn name(&self) -> &str;
    pub fn source(&self) -> &AgentSource;
    pub fn description(&self) -> Option<&str>;
}

pub struct AgentCatalog { /* entries in discovery order + name index */ }
impl AgentCatalog {
    pub fn builder() -> AgentCatalogBuilder;
    pub fn get(&self, name: &str) -> Option<&AgentDefinition>;
    pub fn entries(&self) -> impl Iterator<Item = &AgentDefinition>;
    pub fn index_of(&self, name: &str) -> Option<usize>;
    pub fn next_after(&self, name: &str) -> Option<&AgentDefinition>;  // Shift+Tab cycling
    /// Resolve to a runnable spec, substituting `model` wherever no provider was pinned.
    pub fn resolve(&self, name: &str, model: &str) -> Result<AgentSpec, AgentCatalogError>;
}

pub struct AgentCatalogBuilder { /* private */ }
impl AgentCatalogBuilder {
    pub fn with_builtins(self) -> Self;                                   // build, plan
    pub fn with_config_agents(self, &[AgentSpec]) -> Result<Self, AgentCatalogError>;
    pub fn with_directory(self, impl AsRef<Path>) -> Result<Self, AgentCatalogError>;
    pub fn with_file(self, impl AsRef<Path>) -> Result<Self, AgentCatalogError>;
    pub fn build(self) -> AgentCatalog;
}
```

**Reuse:** `resolve_agent(active, provider, &[AgentSpec])` keeps its public signature
(`pluto-engine/tests/agents_test.rs` covers it) but is reimplemented as a thin wrapper over
the builder, so there is exactly one validation implementation.

### Precedence

| Order | Source | On collision with a built-in |
|---|---|---|
| 1 | built-ins `build`, `plan` | — |
| 2 | `[[agents]]` in `config.toml` | hard `ReservedName` error (today's behavior) |
| 3 | `~/.pluto/agents/*.md`, sorted | hard `ReservedName` error |
| 4 | `--agent-file` | **allowed**, `tracing::warn!` — a one-shot deliberate override, and ACP's use case |

Collision between 2 and 3, or within 3 → hard `DuplicateName { name, first, second }`. Two
persistent user-authored definitions of one name is a mistake, not a precedence question;
shadowing would make editing the wrong file look like a no-op. Non-`.md` files are skipped
silently; a missing `~/.pluto/agents` is not an error.

### Errors (`thiserror`, per AGENTS.md)

`AgentCatalogError { Io{path,#[source]}, MissingFrontmatter{path},
UnterminatedFrontmatter{path}, Frontmatter{path,#[source] toml::de::Error},
EmptyBody{path}, ReservedName{name,source}, DuplicateName{name,first,second},
Unknown(String) }`, every variant carrying the path — context attached where the detail
exists. Add `impl From<AgentCatalogError> for AgentError` → `AgentError::Configuration`.

### CLI wiring (bootstrap only; no live switching yet)

- `pluto-cli/src/paths.rs`: `pub fn agents_dir() -> Result<PathBuf>` → `~/.pluto/agents`.
- `pluto-cli/src/config.rs`: `agent_arg(&[String])`, `agent_file_arg(&[String])` in the
  hand-rolled style of the existing `resume_arg`/`theme_file_arg` (support `--agent X`,
  `--agent=X`, reject repeats). **No clap** — the ad-hoc parsing is deliberate.
- `pluto-cli/src/runtime/bootstrap.rs`: build the catalog before the spec; `--agent`
  overrides `config.agent.active`; `--agent-file`'s definition becomes active. Fatal on
  failure with `.context("failed to load ~/.pluto/agents")`.
- `pluto-cli/src/runtime/headless.rs`: `RunArgs` gains `agent` / `agent_file`; two arms in
  `parse_args`.

**Tests:** extend `pluto-engine/tests/agents_test.rs` — markdown round-trip, all four
precedence rules, duplicate, reserved, malformed frontmatter, empty body. `tempfile` is
already a dev-dep.

---

## Phase 3 — One resolver seam, and the queued swap

### Generalize `ModelSwitchResolver` → `SpecResolver`

`agent/runner.rs`:

```rust
/// The live behavior identity: which agent, on which model. One type so the two
/// cannot drift apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSelection { pub agent: String, pub model: String }

pub type SpecResolver = Arc<dyn Fn(&AgentSelection) -> Result<Arc<dyn Agent>> + Send + Sync>;
```

`ModelSwitchResolver` is **removed**, not aliased (3 call sites: `session::assemble`,
`bootstrap::model_switch_resolver`, `with_model_switching`). A compat alias would be exactly
the speculative layer AGENTS.md forbids.

Runner state collapses the two facts under one lock — replace
`spec: RwLock<Arc<dyn Agent>>` with `active: RwLock<Active>` where
`struct Active { selection: AgentSelection, spec: Arc<dyn Agent> }`, and
`model_switch` → `resolver: Option<SpecResolver>`.
`with_model_switching(resolver)` → `with_spec_resolver(selection, resolver)`.
`fn spec(&self)` keeps its signature; add `fn selection(&self)`.

A single private `apply(&self, AgentSelection)` does resolve → validate provider → swap.
`set_model(id)` and the new `set_agent(name)` both become one-line wrappers over it, each
carrying the other half of the selection forward. `request_model_switch_with_options` is
externally unchanged.

**CLI resolver** — `bootstrap::spec_resolver` replaces `model_switch_resolver`, closing over
`Arc<AgentCatalog>` + `config.models` + `fallback_tokens`:

```rust
Arc::new(move |sel: &AgentSelection| {
    let spec = catalog.resolve(&sel.agent, &sel.model)?;
    let window = models.get(&sel.model).and_then(|e| e.max_context_size)
                       .unwrap_or(fallback_tokens);
    Ok(Arc::new(sized_agent(spec, window)))
})
```

This reuses the existing `sized_agent` (`bootstrap.rs:203`) and fixes budget derivation on
**agent** swap too: the catalog holds specs unsized, so the `Some`/`None` "author decided vs
nobody said" distinction survives every round-trip.

**Fix the `max_turns` limitation while here.** Today `run_loop` reads `max_turns` once in
its prologue, so a swap never changes it (documented as an accepted limitation on the `spec`
field). Delete that binding, read it inside the `entering_llm` branch — one `RwLock` read
per LLM turn is nothing against an HTTP round-trip — and delete the stale comment. Add an
engine test: swap to an agent with a smaller `max_turns` mid-session, assert the new limit
governs.

### Queued swap

The queue is a **`run_loop` local**, not runner state and not FSM state: `run_loop` solely
owns the live state so "am I idle" needs no second copy, and a turn-scoped intent persisted
into `agent_states` would resurrect stale across a restart.

New input (`protocol.rs`): `AgentInput::AgentSwitchRequested { agent: String }`.
New events: `AgentEvent::AgentSwitchAccepted { agent }`, `AgentSwitchQueued { agent }`,
`AgentSwitchRejected { agent, reason }`.
New runner API: `pub async fn request_agent_switch(&self, agent: &str) -> Result<()>`.

In `run_loop`, immediately after `let previous = state.clone();`, intercept
`AgentSwitchRequested` **before any FSM pass** and `continue` — a switch is not an FSM input,
so no transition and no persistence:

- resolve eagerly, so a typo'd name is **rejected now**, not silently at turn end;
- `Idle` / `Faulted` → `apply` + `AgentSwitchAccepted`;
- otherwise → `pending_agent = Some(name)` + `AgentSwitchQueued`.

At the bottom of the loop body, after `state = next;`: if the new state is `Idle`/`Faulted`
and `pending_agent.take()` is `Some`, **re-resolve** (the model may have changed between
queue and boundary; replaying a stale spec would run the new agent on the old model's
budget) and emit `Accepted` or `Rejected`. `pending_agent` is a single `Option` — last
request wins, which is what three fast Shift+Tab presses should mean.

Mock drivers and headless replace `run_loop`, so they get the immediate `set_agent` path
only; document that on `request_agent_switch`.

### Every match site that must gain arms (no catch-alls, per AGENTS.md)

| Site | Action |
|---|---|
| `agent/fsm.rs` `transition()` | 5 state arms — **replace each `_ =>` with explicit variant lists**; `AgentSwitchRequested` is identity in all five |
| `agent/runner.rs` `run_loop` — cancel pre-pass, handle-cleanup pass, dispatch pass | enumerate the `_ => {}` arms; the early `continue` means none is reached, but silence on the next variant is the trap |
| `pluto-engine/tests/agent_fsm_test.rs` | assert the switch request is state-neutral in every state |
| `pluto-cli/src/ui/model/agent.rs:132` | exhaustive today — add 3 arms (`{}`; `UiState` owns them, same shape as `ModelSwitch*`) |
| `pluto-cli/src/runtime/headless.rs:330` | exhaustive today — add 3 arms (`{}`) |
| `pluto-cli/src/ui/state.rs:346` `reduce_agent` | **has an `event =>` catch-all — replace it** with explicit arms, then add the 3 new. Without this the queued-swap notice silently never reaches the screen |
| context policy tests | keep the history-budget assertions under `context.rs` |

---

## Phase 4 — CLI preferences store (`~/.pluto/state.toml`)

**Why a separate file, not `config.toml`:** `CliConfig::persist_ui*` round-trips through
`toml` 0.8 `Value`, which is not format-preserving — it already destroys comments and key
order in the hand-authored config on every write. MRU lists are written on *every* accepted
switch, multiplying that damage; and they are machine state, not configuration.

`pluto-cli/src/state.rs`:

```rust
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CliState {
    #[serde(default)] pub recent_models: Vec<String>,
    #[serde(default)] pub recent_agents: Vec<String>,
    #[serde(default)] pub last_agent_by_workspace: BTreeMap<String, String>,
}
impl CliState {
    /// Missing or malformed state falls back to default with a `tracing::warn!`
    /// (the theme resolver is the reference) — corrupt preferences must not stop
    /// the TUI from starting.
    pub fn load(path: &Path) -> Self;
    pub fn store(&self, path: &Path) -> Result<()>;
    pub fn touch_model(&mut self, id: &str);                      // front, dedup, cap 8
    pub fn touch_agent(&mut self, name: &str, workspace: &Path);
}
```

`paths.rs` gains `state_path()`. Written on the **existing** `UiEffect::PersistPreferences`
inside `runtime/effects.rs` — no new effect variant, no new UI concept. `ExecuteContext`
gains `state: &'a mut CliState`. `ui/` never names `CliState`; it is read once in
`bootstrap.rs` (to seed picker ordering) and written only in `effects.rs`. `CliState` is not
a `HistoryStore`, so the generic-bound situation is untouched.

**`[ui] mode` migration** (same phase — it touches the same persisters):
- `UiConfig.mode: String` → `Option<String>`, doc-commented deprecated, **read-only**.
- One-time in `bootstrap.rs`: if `config.agent.active` is still the default `"build"` and
  `ui.mode == Some("plan")`, start on `plan` and `tracing::info!` the migration.
- Persisters change `mode: &str` → `agent: Option<&str>` and write `[agent] active` — the
  key the engine already reads — dropping `[ui] mode`. Affects `persist_ui`,
  `persist_ui_with_effort`, `persist_ui_with_statusline`,
  `persist_ui_with_statusline_ordered`, their five tests, and `effects.rs`.

---

## Phase 5 — TUI: agents everywhere, Mode/Ctrl+T out (one commit)

### Screen state — `pluto-cli/src/ui/model.rs`

Remove `pub enum Mode` (line 255), `Screen::mode`, `Screen::toggle_mode` (line 1284). Add
`agent: String`, `agent_choices: Vec<AgentChoice>`, `pending_agent_switch`, `queued_agent`.

`AgentChoice { name, description, source_label }` lives in a new `ui/agent_picker.rs` — the
UI must not import `AgentDefinition`/`AgentSource`. `bootstrap.rs` maps `AgentCatalog` →
`Vec<AgentChoice>` and passes it through `RunAppArgs`, exactly as
`models: BTreeMap<String, ModelDescriptor>` is passed today.

Methods mirror the model path at `model.rs:1341-1440` one-for-one: `set_agent_catalog`,
`open_agent_picker`, `request_agent_switch(name, persist)`, `accept_agent_switch`,
`queue_agent_switch`, `reject_agent_switch`, `cycle_agent`. `prepare_overlay_effect` gains a
`RequestAgentSwitch` branch guarding on `pending_agent_switch`, matching the model branch.

### Overlay — `ui/overlay.rs`, `ui/agent_picker.rs`, `ui/components/agent_picker.rs`

`OverlayState` becomes `{ ModelPicker(..), AgentPicker(..) }`, forcing arms in
`model_picker_ref`, `presentation` (`Inline`), and `handle_key`. `AgentPickerState` is a
simpler `ModelPickerState` — search buffer + selection index, no provider tabs, no effort
axis, so `Tab`/`BackTab`/`Left`/`Right` are inert inside it. Enter →
`OverlayAction::CloseAndEmit(UiEffect::RequestAgentSwitch { name, persist: true })`.
Enumerate `handle_key`'s `_ => Noop` while the file is open.

### Command — `ui/command.rs`, `ui/command/dispatch.rs`

- `pub const AGENT_SELECT_COMMAND: &str = "pluto.agent.select";`, path `/agent`,
  `ArgumentSchema::Enum` over catalog names, so `/agent reviewer` works without the picker.
- `builtin_registry(catalog, models, agents: &[AgentChoice])` — third parameter. Call sites:
  `runtime/event_loop.rs`, `benches/commands.rs:19`, `command.rs::test_registry`,
  `ui/bench.rs`.
- Overlay escape hatch: `model.rs:1091`'s `MODEL_SELECT_COMMAND` branch gets a sibling for
  `AGENT_SELECT_COMMAND` → `open_agent_picker()`. Bare `/agent` opens the picker;
  `/agent <name>` dispatches directly.
- `dispatch.rs`: `BuiltInCommand::Agent` + `DispatchPlan::Agent(String)` arms. Keep the
  `_ =>` at `dispatch.rs:125` — that one is a legitimate unknown-command guard.

### Effects — `ui/contract.rs`, `runtime/effects.rs`

`UiEffect::RequestAgentSwitch { name, persist }` → `runner.request_agent_switch(&name)`, and
on the persist path `state.touch_agent(&name, workspace)`. `persist_ui_config` passes
`Some(screen.agent.as_str())`.

### Shift+Tab — `ui/state.rs` `reduce_key`

Add `Key::BackTab => self.model.cycle_agent().into_iter().collect()` alongside the
`Ctrl('l')`/`Ctrl('o')` arms — i.e. **after** the overlay early-return (`state.rs:237`), the
approval guard, and the statusline-editor guard, so BackTab inside the model picker still
cycles providers and BackTab at an approval prompt is still swallowed. `cycle_agent` returns
`None` when a switch is already pending or fewer than two agents exist.

Delete the `Key::Ctrl('t')` arm, and `KeyCode::Char('t') if control` from `translate_key`
(`event_loop.rs:586`) plus its unit tests.

### Statusline

`StatusLine::Mode` → `StatusLine::Agent`, label `"agent"`; `from_label` accepts `"mode"` as
a legacy alias with a `tracing::debug!` and writes `"agent"` thereafter. Render
(`ui/components/status.rs:38`) `[build]`, or `[build →plan]` when `queued_agent` is set.

**The queue notice the user required:** `queue_agent_switch` also calls
`cement_session_update("Agent switch to {next} queued; applies when this turn ends")` — the
same mechanism `toggle_mode` used for "Mode changed to X", so the transcript keeps a durable
record while the statusline carries the live indicator.

---

## Phase 6 — Docs

`docs/ARCHITECTURE.md` agent section; `docs/plans/done/ACP_FRONTEND_PLAN.md` cross-ref
(`--agent-file` is now real, and its TOML-spec assumption is superseded by the `.md`
format); new `docs/AGENTS_AUTHORING.md` for the file format; **correct the proptest claim in
`AGENTS.md`**; move nothing to `docs/plans/done/` until Phase 5 lands.

---

## Profiling and benchmark gate (AGENTS.md requirement)

**`ui/profile.rs` — no change needed, and here is why.** The agent picker returns
`FramePresentation::Inline`, identical to the model picker: no new render state, no new
repaint-volume class, no reflow change. The three profilers (`resize`,
`large_cement_append`, `theme_switch`) measure render/reflow volume and none of their frame
counts move. Removing `Ctrl+T` deletes an interaction that has no profiler workload today,
so nothing is orphaned.

**`ui/bench.rs` — two additions**, both through production paths with production injected
dependencies (no test-only helpers), mirroring the model-picker workloads at lines 278/788:
1. open agent picker → filter → Esc, via `Screen::open_agent_picker` + `handle_overlay_key`;
2. `Key::BackTab` cycling through `UiState::reduce` — a **genuinely new recurring hot path**
   (a global binding evaluated on every keystroke dispatch), so it needs a representative
   workload: `reduce_key` → `cycle_agent` → effect vector.

**Benches.** `benches/commands.rs::production_registry()` takes the new parameter — seed it
with three representative `AgentChoice`s so the enum schema is production-equivalent, not
empty. `benches/instructions.rs` (iai-callgrind) and `benches/allocations.rs` (dhat)
**assert** budgets and will trip on the larger registry: re-baseline in the same commit as
`/agent` and **state before/after numbers in the handoff** — a silent budget bump is exactly
what this gate exists to catch.

**Goldens.** The `[build]` statusline text is unchanged (the default agent is still named
`build`), so the ~20 snapshots containing it should not churn — verify with a dry
`cargo insta test` before accepting anything. `palette-open-*` and `long-command-*` **will**
churn from the added `/agent` row. New goldens: agent picker open at widths 20/40/80, and a
width-20 + width-80 statusline golden with `queued_agent = Some(_)` (`[build →plan]` is the
widest new string; its truncation must be reviewed, not guessed).

---

## Verification

Per phase:

```
cargo test -p pluto-engine
cargo test -p pluto-cli
cargo check -p pluto-cli --all-targets
cargo clippy -p pluto-cli --all-targets -- -D warnings
cargo fmt --check
```

Phase 5 additionally: `cargo insta review`, then re-run
`cargo bench -p pluto-cli --bench instructions --bench allocations` and record the
re-baselined budgets.

End-to-end, after Phase 5:

1. `mkdir -p ~/.pluto/agents` and write a `reviewer.md` with read-only `tools`.
2. `cargo run -p pluto-cli` → `/agent` lists build, plan, reviewer with descriptions;
   picking `reviewer` updates the statusline to `[reviewer]`.
3. Ask it to write a file → the write tool is **absent from the model's schema list** and a
   forced call is rejected. This is the check that proves the swap reached the engine, which
   `Ctrl+T` never did.
4. Send a prompt, then press Shift+Tab mid-turn → statusline shows `[reviewer →build]`, the
   transcript cements the "queued" line, and the swap lands at turn end.
5. `cargo run -p pluto-cli -- --agent reviewer` and
   `cargo run -p pluto-cli -- run --agent-file ./reviewer.md --prompt-file p.txt` both start
   on the custom agent; the headless JSONL carries the agent name.
6. Confirm `~/.pluto/state.toml` gains `recent_agents` while `~/.pluto/config.toml` keeps its
   `[agent] active` and loses `[ui] mode`.

| Phase | Scope | User-visible |
|---|---|---|
| 1 | engine `agent/` split, pure move | no |
| 2 | catalog + markdown loader + `--agent`/`--agent-file` | flags only |
| 3 | `SpecResolver`, `max_turns` fix, queued swap, new events | no |
| 4 | `CliState`, persister signatures, `[ui] mode` migration | no |
| 5 | `/agent`, picker, Shift+Tab, Mode/Ctrl+T removal, statusline | **yes — the cut** |
| 6 | docs | no |
