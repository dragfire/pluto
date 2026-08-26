# UI Experiment Gate — Implementation Plan

## Status
Implemented 2026-08-22. **Complete as of 2026-08-26**: phases 1–6 shipped, and
phase 7 graduated all five flags to Default — `unified-pickers`,
`palette-groups`, `terminal-blocks`, `phased-llm-live`, `state-band` — then
deleted the gate itself. `Experiment` and `Experiments` are gone; what remains
in `pluto-cli/src/ui/experiments.rs` is the retirement graveyard, which accepts
the five retired labels and explains them, and still reports unrecognised
names. A future experiment re-adds the typed registry there.

Two deviations from this document, both deliberate:

- The graveyard (§7.3) did not land on its own as §7.7 assumed. With nothing
  yet retired, `RETIRED` would have been an empty table and `RetiredAs` dead
  code that `AGENTS.md` forbids, and the "moves no snapshots" check would have
  had nothing to assert. It shipped with the first graduation instead.

- `terminal-blocks` graduated without the live budget stop and live fault
  §7.5 asked for. Its off path did not merely word a fault differently: it left
  the fault *live*, so the next prompt deleted the receipt whose own text told
  the user to send that prompt. Withdrawing the flag would have reinstated that
  defect, which makes Default the only outcome the code supports.

The `state-band` graduation also deleted the `phase` status-line segment. The
band owns the phase word, so the segment could never render again; an old
`[ui] statusline` naming it is dropped the way any unknown segment already was.

Per-phase handoffs carry the detail this document deliberately does not:
`docs/plans/done/UNIFIED_PICKERS_HANDOFF.md` (shipped) and
`docs/plans/done/STATE_BAND_HANDOFF.md` (shipped). The Phase 2, 3 and 4 handoffs were written
outside the repository and are gone; their commits (`2587dc2`, `f2f2309`,
`0ac4b77`) and this document are what survive of them. Write later handoffs
here, not in a scratch directory.

Phase 3 (`terminal-blocks`) shipped 2026-08-21 from its own handoff, not from
the low-resolution row in the table below. It added four snapshots and modified
no pre-existing one. Cancelled-turn rendering was explicitly out of its scope
and remains follow-up work.

Phase 4 (`palette-groups`) deliberately shipped before the table's original
Phase 4 (`unified-pickers`) on 2026-08-22. The grouped palette establishes the
shared hint vocabulary and availability language that the five picker surfaces
must consume; implementing the listed order would have built that component
twice. `unified-pickers` became Phase 5.

Phase 5 (`unified-pickers`) shipped 2026-08-22 and is the one phase where a
pre-existing snapshot legitimately moved. Its `OpenPicker` sweep step was
initially gated behind the experiment; ungating it — the experiment selects the
renderer, not whether the overlay exists — immediately failed the sweep on the
**legacy** path, with every flag false. Picker titles were emitted as unbounded
styled spans and bypassed row truncation, so `/model`, `/permissions` and
`/agent` wrote past the terminal's wrap-pending column at narrow widths. That
defect predates this plan. The fix moved
`pluto_cli__ui__view__tests__agent-picker-20.snap`, three named seeds in
`ui::regression_seeds` record it, and the generated proptest seed is committed.

Standing gap across Phases 3, 4 and 5: none shipped the mutation report
§2.6 requires, and it was raised in review each time. Every mutation
verifying those phases was run by the reviewer instead. The requirement is not
bookkeeping — it exists to catch what a reviewer does not think to try, and on
Phase 3 an author-drawn mutation found a hardcoded indent that no test was
looking for.

Phase 1 and Phase 2 were implemented in one working-tree change rather than
separate review commits, so the plan's requested independent review boundary
was not followed. The six Phase 2 snapshots are the only new snapshot files;
no pre-existing `.snap` file was modified. The final acceptance gates passed,
including the 1024-case repaint sweep and the mutation checks recorded in §2.6.

Companion artifact (the design study this implements): `Pluto Interface
Directions`, https://claude.ai/code/artifact/0df529ee-59a2-49fc-82b1-dccdf72f4013
— **private to its author and not reachable from a build environment.** Do not
send an agent to fetch it. What each phase needs is reproduced in that phase's
handoff; `docs/plans/done/STATE_BAND_HANDOFF.md` carries the Direction B excerpt.

## Why this exists

The design study recommends six changes to the interactive UI. Every one of
them alters committed goldens, and one of them (a pinned state band above the
composer) is a **variable-height live region** — precisely the shape
`ui::repaint_invariants` exists to guard. Landing them directly means a large,
unreviewable diff in which a regression in the current rendering is
indistinguishable from an intended change to the new one.

The gate makes each change independently landable, independently revertible at
runtime, and — critically — makes the **off** path byte-identical to today by
construction, so every existing `.snap` stays untouched and remains a live
regression check while the experiments are developed.

## Scope

**In scope, fully specified:**
- Phase 1 — the flag mechanism (`ui::experiments`), config + env resolution,
  plumbing onto `Screen`, sweep coverage, test hermeticity.
- Phase 2 — `phased-llm-live`, implemented end to end as the vertical slice
  that proves the gate.

**In scope, specified at lower resolution (each gets its own handoff before
implementation):** Phases 3–6 (`terminal-blocks`, `palette-groups`,
`unified-pickers`, `state-band`). All four have shipped from their own
handoffs; they remain here because Phase 1 registered their names and their
shape constrains the Phase 1 API.

**Explicitly out of scope:** any change to `pluto-engine`. Everything below is
renderer- and reducer-side. In particular, `LlmPhase` is *already* derivable in
the UI from the events it receives (see Phase 2); do not add an engine event
for it.

## Design contract

Stated before editing, per `AGENTS.md` "Design-before-code" §8.

- **Boundary.** An experiment flag is *render policy*. It is resolved once, at
  bootstrap, and carried on `Screen` as inert data. Views and behaviors read it
  through a getter; nothing below `main` reads the environment or the config
  file. `pluto-tui` never learns the flag exists — it is a framework, and the
  boundary check in `AGENTS.md` (`rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src`)
  is the enforcement.
- **Variation point.** The set of experiments. Adding one is: a variant on
  `Experiment`, a field on `Experiments`, a getter, an arm in `from_label`, and
  a row in the graduation table. No call site compares a string.
- **Failure modes.** (a) An unknown name in config or env — typed error,
  collected, surfaced as a startup notice, the *known* names beside it still
  apply. (b) A stale flag with no exit — addressed by the mandatory graduation
  entry, not by hoping. (c) A developer's shell leaking into a test run —
  addressed by explicit env scrubbing in all three harnesses (see Traps).

## Phase 1 — the gate

### 1.1 New file: `pluto-cli/src/ui/experiments.rs`

Register the module in `pluto-cli/src/ui/mod.rs`.

```rust
//! Runtime-gated UI experiments.
//!
//! Every flag defaults to off, so `Experiments::default()` renders exactly
//! what shipped. That is what lets the committed goldens stay untouched while
//! an experiment is developed against new ones beside them.

/// One gated behavior. This is the *only* place a name is classified; no call
/// site compares an experiment string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Experiment {
    /// Distinct live renderings for connecting / reasoning / streaming.
    PhasedLlmLive,
    /// Budget-exhausted and faulted render as blocks, not transcript prose.
    TerminalBlocks,
    /// The five list surfaces share one component and one hint vocabulary.
    UnifiedPickers,
    /// Grouped palette root, affordance glyphs, fuzzy match, availability.
    PaletteGroups,
    /// Pinned state rows above the composer.
    StateBand,
}

impl Experiment {
    pub const ALL: [Experiment; 5] = [ /* … */ ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::PhasedLlmLive => "phased-llm-live",
            Self::TerminalBlocks => "terminal-blocks",
            Self::UnifiedPickers => "unified-pickers",
            Self::PaletteGroups => "palette-groups",
            Self::StateBand => "state-band",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> { … }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown UI experiment `{name}` (from {source}); known: {known}")]
pub struct UnknownExperiment {
    pub name: String,
    pub source: ExperimentSource,
    pub known: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExperimentSource { Config, Environment }

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Experiments { /* one private bool per variant */ }

impl Experiments {
    /// Resolve the active set. `env` **replaces** `configured` entirely when
    /// present, including when it is present and empty — that is what makes
    /// `PLUTO_UI_EXPERIMENTS=` a working "off switch" from the shell. A merge
    /// would let config turn something on that the shell cannot turn off.
    pub fn resolve(
        configured: Option<&[String]>,
        env: Option<&str>,
    ) -> (Self, Vec<UnknownExperiment>) { … }

    pub fn enabled(self, experiment: Experiment) -> bool { … }
    pub fn phased_llm_live(self) -> bool { … }
    // … one getter per variant

    /// Test-only constructor. Production builds resolve from config/env only.
    #[cfg(test)]
    pub fn with(experiments: &[Experiment]) -> Self { … }
}
```

Rules Codex must not deviate from:

- `resolve` **collects** unknown names and still returns the recognised ones.
  One bad entry must not discard the good ones beside it (`AGENTS.md` §5).
- Parsing is on `,` **and** whitespace, entries trimmed, empty entries skipped,
  duplicates idempotent, matching is case-sensitive against `label()`.
- No `unwrap`/`expect` outside `#[cfg(test)]`.
- `Experiments::with` is `#[cfg(test)]`, **not** `#[allow(dead_code)]`. If a
  production caller ever needs it, that caller lands in the same commit that
  removes the attribute (`AGENTS.md` "Dead code").

### 1.2 Config: `pluto-cli/src/config.rs`

Add to `UiConfig` (around line 87), after `activity_detail`:

```rust
/// Opt-in UI experiments, by label. Unknown names are reported at startup
/// and ignored; the recognised names beside them still apply. Never written
/// back by `persist_ui_*` — an experiment is edited by hand or set in the
/// environment, deliberately not surfaced as a picker, so the set cannot
/// accumulate into a shadow settings surface.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub experiments: Option<Vec<String>>,
```

Add `experiments: None` to the `Default` impl.

**Do not touch `persist_ui_with_statusline_ordered`.** It reads the file into a
`toml::Value`, mutates only named keys, and writes back — so an `experiments`
key under `[ui]` already survives a config rewrite. Add a test that pins this
(see 1.6); it is the kind of behavior that is true today and silently stops
being true.

### 1.3 Model: `pluto-cli/src/ui/screen.rs`

- Add a private field to `Screen` (near `layout`, line ~1001):
  `experiments: Experiments,`
- Initialize to `Experiments::default()` in `Screen::new` (line ~1109).
- Add `pub fn experiments(&self) -> Experiments`.
- Add `pub(crate) fn set_experiments(&mut self, experiments: Experiments)`.

`Experiments` is `Copy`, so the getter returns by value and views never hold a
borrow of `Screen` for it.

### 1.4 Bootstrap: `pluto-cli/src/ui/state.rs` + `pluto-cli/src/runtime/event_loop.rs`

`Screen`'s field is private and every production write goes through the
reducer, exactly as `apply_config` documents at `state.rs:68`. Rather than add
a sixth `apply_config_with_…` overload to the existing telescoping chain,
**collapse the chain into one struct**:

```rust
// state.rs
#[derive(Debug, Default, Clone)]
pub struct ConfigDefaults<'a> {
    pub layout: Option<UiLayout>,
    pub statusline: Option<&'a [String]>,
    pub statusline_order: Option<&'a [String]>,
    pub activity_detail: Option<ActivityDetail>,
    pub experiments: Experiments,
}

impl Reducer {
    pub fn apply_config(&mut self, defaults: ConfigDefaults<'_>) { … }
}
```

Delete `apply_config_with_statusline` and
`apply_config_with_activity_detail`; update the two call sites
(`runtime/event_loop.rs:127`, `ui/bench.rs:763`) and the tests that use them.
This is in scope: the plan adds a fifth parameter to a chain that is already
four deep, and leaving it would make the sixth someone else's problem.

In `runtime/bootstrap.rs`, resolve once:

```rust
let (experiments, unknown) = Experiments::resolve(
    cli_config.ui.experiments.as_deref(),
    std::env::var("PLUTO_UI_EXPERIMENTS").ok().as_deref(),
);
for problem in &unknown {
    tracing::warn!(%problem, "ignoring unknown UI experiment");
}
```

Carry `experiments` and `unknown` to the event loop alongside the other UI
config values it already threads. This is the **only** `env::var` read for
experiments in the codebase; a second one is a review rejection.

### 1.5 Startup notice for unknown names

A `tracing::warn!` alone is not enough — the interactive TUI does not show the
log. For each `UnknownExperiment`, cement one `LiveContent::SessionUpdate`
notice at session start, phrased for a person:

```
! ignoring unknown UI experiment "state_band" from config.toml
  did you mean "state-band"? known: phased-llm-live, terminal-blocks,
  unified-pickers, palette-groups, state-band
```

Include the "did you mean" only on a case-insensitive or
underscore/hyphen-normalised hit; otherwise list the known set alone. Do not
guess with an edit-distance library — a new dependency for this is not worth it.

### 1.6 Tests for Phase 1

In `ui/experiments.rs` (`#[cfg(test)]`):

1. `default_enables_nothing` — `Experiments::default()` reports false for
   every variant in `Experiment::ALL`. Loop over `ALL`; do not write five
   asserts, or the sixth variant will be added without one.
2. `every_variant_round_trips_its_label` — `from_label(v.label()) == Some(v)`
   for all of `ALL`, and labels are unique.
3. `unknown_names_are_collected_and_the_rest_still_apply` — input
   `["phased-llm-live", "nope", "state-band"]` yields both known flags on and
   exactly one `UnknownExperiment` naming `nope`.
4. `environment_replaces_config_rather_than_merging` — config
   `["state-band"]`, env `"phased-llm-live"` ⇒ state-band **off**.
5. `empty_environment_disables_everything` — config `["state-band"]`, env
   `Some("")` ⇒ all off. Distinguish from env `None` ⇒ config applies. These
   two cases are the whole reason `env` is `Option<&str>` and not `&str`.
6. `whitespace_and_duplicates_are_tolerated` — `" a , a ,, b "` shape.
7. `unknown_experiment_error_names_its_source` — the `Config` vs
   `Environment` discriminant survives into the error.

In `config.rs`: `experiments_survive_a_config_rewrite` — write a config
containing `[ui] experiments = ["phased-llm-live"]`, call
`persist_ui_with_statusline_ordered`, re-parse, assert the key is still there
alongside the newly written `layout`.

In `ui/state.rs`: `apply_config_sets_experiments_on_the_model`.

### 1.7 Sweep coverage: `pluto-cli/src/ui/repaint_invariants.rs`

Add `Experiments` as a sweep dimension next to `layout` and `detail`
(line ~35):

```rust
experiments in prop_oneof![
    Just(Experiments::default()),
    Just(Experiments::with(&[Experiment::PhasedLlmLive])),
],
```

then `screen.set_experiments(experiments);` beside `screen.set_activity_detail(detail)`.

Each phase adds its own `Just(...)` arm as it lands. Do **not** use a
combinatorial power set of all five flags: the sweep is already
(steps × width × height × layout × detail), and multiplying by 32 buys
coverage of combinations no user will run before the individual flags are
even correct. One arm per shipped experiment, plus the default.

Update the module doc comment to say experiments are a swept dimension and
why.

### 1.8 Acceptance for Phase 1

All must hold with **no `.snap` file modified, added, or deleted**:

```
cargo test -p pluto-cli
cargo test -p pluto-tui --all-features --all-targets
cargo test -p pluto-cli --test mock_headless
PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants
cargo check -p pluto-cli --all-targets
cargo check -p pluto-tui --all-targets
cargo clippy -p pluto-cli -p pluto-tui --all-targets -- -D warnings
cargo fmt --check
rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src   # no matches
rg -n 'PLUTO_UI_EXPERIMENTS' pluto-cli/src                                  # exactly one hit, in bootstrap.rs
```

A modified golden in Phase 1 means the gate is not inert. Investigate; do not
`cargo insta accept`.

## Phase 2 — `phased-llm-live` (the proving slice)

### 2.1 The defect being fixed

`AgentState::AwaitingLlm` carries `LlmPhase::{Connecting, Streaming,
Reasoning}`. On screen all three currently reduce to one row —
`⠋ Thinking…` from `LiveContent::Spinner { label: "Thinking" }`, set in
`Screen::submit_input` (`screen.rs:2156`). A user cannot tell a slow network
from a reasoning model from a stalled stream. "Is it stuck?" is the single most
common question this UI cannot answer.

### 2.2 The phase is already derivable — do not touch the engine

| Phase | UI-side signal |
|---|---|
| `Connecting` | `Spinner` live content, no chunk received yet this turn |
| `Reasoning` | first `AgentEvent::ReasoningChunk` ⇒ `LiveContent::Reasoning` |
| `Streaming` | first `AgentEvent::TextChunk` ⇒ `LiveContent::Markdown` |

The existing `LiveContent` transitions already encode it. Phase 2 is a
rendering change plus one new label payload — **no new `AgentEvent`, no
`pluto-engine` diff.**

### 2.3 Elapsed time without a clock in the model

The new rows show elapsed seconds. `Screen` must stay deterministic — goldens
and the proptest sweep both render it directly — so **do not put an `Instant`
in the live content**.

`Screen::tick` (`screen.rs:2706`) already advances only while busy, and
`TICK_INTERVAL` is 80 ms (`ui/contract.rs:227`). Therefore:

- Reset `self.tick = 0` in `submit_input`, so `tick` is turn-relative.
- Derive `elapsed = TICK_INTERVAL * tick as u32`, rendered to a floored tenth
  below 60 seconds (`4.9s`), switching to `m:ss` at 60 s. Flooring keeps the
  display aligned with the exact 5-second and 60-second hint boundaries.
- Add `Screen::elapsed_for_tick` and `Screen::turn_elapsed` so the arithmetic
  exists once. `Screen::live_elapsed` uses a reasoning-window watermark for
  the thinking header; the receipt stores the difference when text arrives.

Note in a comment that this is a tick count, not a wall clock: it under-reports
if the tick task is starved. That is acceptable for a progress hint and is why
it is not used for anything billable. `tokio::time::interval` defaults to burst
catch-up, so ordinary scheduling jitter self-corrects.

Resetting `tick` also restarts the spinner animation at frame 0 each turn,
which is a cosmetic improvement and affects no golden (goldens set `tick`
explicitly).

### 2.4 Rendering

Extend the spinner payload rather than adding a parallel live variant:

```rust
LiveContent::Spinner { label: String, detail: Option<SpinnerDetail> }
```

where `SpinnerDetail` carries only the provider/model pair. Elapsed time stays
on `Screen`, because the spinner detail is restored across tool transitions
while the clock has turn- and reasoning-window semantics. Update every
construction site and match arm; **no catch-all `_` arm** (`AGENTS.md` "Types
and APIs").

In `components/transcript/render.rs:550`, branch on
`screen.experiments().phased_llm_live()`:

- **off** — byte-identical to today: `{marker} {label}…`. Assert this with a
  test, not by eye.
- **on, Connecting** — `◇ contacting anthropic · claude-opus-5 · 1.8s` and a
  second dim row `no tokens yet · esc cancels`. Past 5 s the second row becomes
  `slow response · esc cancels`; past 20 s, `still waiting · esc cancels`.
  Thresholds are named consts with a comment on why those numbers.
- **on, Reasoning** — the existing reasoning window gains a rail head
  `╭─ thinking · 0.9s · ctrl+r to fold` and a footer
  `⠹ reasoning · N words · esc cancels`. The count is explicitly a word count,
  not provider token usage.
- **on, Streaming** — the reasoning block collapses to a one-line receipt
  `▸ thought for 14s` the moment assistant tokens arrive, and **no spinner
  renders** — the streaming text is its own progress indicator.
- Status-line gains a `Phase` variant, so `connecting` / `reasoning` /
  `writing` is governed by the same `/statusline` visibility/order mechanism
  as every other segment. Off ⇒ unchanged.

Zen keeps its still marker (`·`) and its one-line discipline: one row, no
second hint row. Its connecting line preserves the clock and elides the model
name when necessary. Below 40 columns, the connecting block drops provider,
model, and the hint, keeping only `◇ contacting · {clock}`; the phase status
segment is hidden at the same boundary.

### 2.5 Tests for Phase 2

- **Off-path identity.** `phased_llm_live_off_renders_the_shipped_spinner` —
  render `detail: None` with the flag off and assert the exact row string, so
  the test drives the shipped fallback arm rather than a duplicate fixture
  arm. The renderer has one shared spinner fallback for both detail shapes.
- **New goldens**, flag on, following the existing naming convention:
  `phased-connecting-80`, `phased-connecting-slow-80`, `phased-reasoning-80`,
  `phased-streaming-80`, `phased-connecting-Zen-40`, `phased-connecting-20`.
  Set `tick` explicitly in each so elapsed is deterministic.
- **Transition test at the reducer, not the renderer.** Drive
  `UiState::reduce` with `submit_input` → `ReasoningChunk` → `TextChunk` and
  assert the live content is `Spinner` → `Reasoning` → `Markdown` and that the
  thought receipt is present after the switch. The test also drives a long
  connection prefix, then asserts the header and receipt use only the 960 ms
  reasoning window. Per `AGENTS.md` "Tests written for a specific bug": drive
  the real entry point, do not hand-build the `LiveContent` whose *use* is in
  question.
- **Threshold boundaries.** Assert elapsed durations exactly at 5 s and 20 s
  and just before each boundary. The off-by-one in a `>` vs `>=` here is
  invisible to every other test.
- **Seed.** Add `ui::regression_seeds::phased_live_never_double_renders_the_thought`
  — the reasoning receipt and the reasoning window must not both be on screen.
- **Sweep.** The `PhasedLlmLive` arm from 1.7 now exercises real divergent
  rendering. Run the 1024-case pass.

### 2.6 Verify the tests can fail

Required by `AGENTS.md`, and the report must show the output. Each mutation
was applied, run, and restored on 2026-08-21:

1. Mutate the shared `LiveContent::Spinner { label, .. }` fallback to render
   `◇ {label}…`. The real off-path test failed:

   ```text
   left: "◇ Thinking…"
   right: "⠋ Thinking…"
   test ...phased_llm_live_off_renders_the_shipped_spinner ... FAILED
   ```

2. Flip the 5 s threshold from `>=` to `>`; the exact-boundary test failed:

   ```text
   left: "no tokens yet · esc cancels"
   right: "slow response · esc cancels"
   test ...connecting_hints_switch_at_the_documented_boundaries ... FAILED
   ```

3. Replace the receipt's `self.reasoning_elapsed()` with
   `self.turn_elapsed()`; the reducer test failed its 960 ms assertion:

   ```text
   assertion failed: ... ThoughtReceipt(elapsed) ...
       *elapsed == Duration::from_millis(960)
   test ...phased_llm_live_transitions_from_connecting_to_receipted_reasoning ... FAILED
   ```

4. **Mutation drawn from the code:** change `REASONING_ROWS` from 3 to 2;
   the fixed-window test failed with `line4` as the first visible row instead
   of `line3`:

   ```text
   left: ["╭─ thinking · 14s · ctrl+r to fold", "∴ line4", "  line5", ...]
   right: ["╭─ thinking · 14s · ctrl+r to fold", "∴ line3", "  line4", ...]
   test ...phased_reasoning_renders_a_three_row_window_and_footer ... FAILED
   ```

These mutations exercise the corrected off path, the phase clock, a boundary
comparison, and a row-slice bound; no regression file was produced.

### 2.7 Profiling gate

`AGENTS.md` requires an explicit decision. Phase 2 adds a render state and
changes expected repaint volume on every busy tick, so it **is** affected:
inspect `ui/profile.rs` and `ui/bench.rs`, and add a workload rendering a busy
screen with the flag on. It must construct `Screen` through the same public
path production uses — no test-only helpers in a profiler.

### 2.8 Acceptance for Phase 2

Everything from 1.8, plus: exactly the six new `.snap` files listed in 2.5,
**and no modification to any pre-existing `.snap`**. Plus the mutation report
from 2.6, with real command output. Profiling and benchmark workloads use the
same production render path and now open the reasoning clock before rendering
the active window.

## Carry-forward notes for Phase 3+

These constraints came out of the Phase 2 review and apply to the next
experiment implementation:

- `StatusLineConfig::visible` is currently a `u8`, with exactly eight segment
  variants. Adding a ninth segment would truncate its visibility bit silently;
  widen or replace the representation before `terminal-blocks` or `state-band`
  adds another status segment.
- A customized `[ui] statusline` is persisted as an explicit list. Older lists
  do not contain `phase`, so the phase word remains hidden when the experiment
  is enabled until the user reaches `/statusline`. Any new segment needs an
  explicit migration/default decision so this does not look like a rendering
  bug.
- `ui::repaint_invariants` has one `prop_oneof` arm per shipped experiment.
  Add the arm in the same change that adds the experiment's rendering; do not
  defer sweep coverage to a later change.

## Phases 3–6 — status and remaining designs

Each unshipped phase needs its own handoff before code. Listed so Phase 1
registers their labels and so the API above is not designed around only one
consumer.

| Flag | Contract | Primary files | Notes / risk |
|---|---|---|---|
| `terminal-blocks` | **Shipped.** `BudgetExhausted` and `Faulted` render as blocks stating cause, what survived, and the recovering key | `components/transcript/render.rs`, `screen.rs` | Faulted states the engine's real rule: `Faulted + Prompt → AwaitingLlm`. `PromptTurnCancelled` was left out of scope |
| `palette-groups` | **Shipped.** Grouped root, `▸`/`⚠` glyphs, subsequence match, three-way availability | `command/builtins.rs`, `components/palette.rs` | Availability is a typed enum (`Available` / `Deferred(reason)` / `Refused(reason)`), never a bool |
| `unified-pickers` | **Shipped.** palette, model, agent, session, permissions share one component and one hint vocabulary | `components/picker.rs`, `filter_list.rs`, the five `*_picker.rs` | `›` owns selection, trailing `▸` keeps "opens a second stage". `provider_setup`, `plan_handoff` and the status-line editor stay out: different input grammars and failure semantics |
| `state-band` | **Shipped.** pinned state rows above the composer; streamed model markdown remains volatile while status, phase, approval, tools, and current terminal state move to the band — see `docs/plans/done/STATE_BAND_HANDOFF.md` | `view/layout.rs`, `components/state_band.rs` | Highest risk was variable-height chrome: `Region::StateBand` is excluded from model cement pressure, the sweep arm is active, and narrow/short terminals shrink the band before composer displacement. **Classified Default** (§7.5): it replaces the inline rail rather than coexisting |

## Phase 7 — graduation and retirement (the final phase)

**Status: not started.** This is the last phase and it is not optional: without
it the gate becomes the thing it was built to prevent. Every phase above adds a
flag; nothing above ever removes one.

### 7.1 The gap this closes

The Design contract in this document asserts a graduation mechanism twice —
"a row in the graduation table", and "(b) A stale flag with no exit — addressed
by the mandatory graduation entry, not by hoping". Neither exists. `grep -in
"graduat|retire|sunset" pluto-cli/src/ui/experiments.rs` returns nothing. Four
phases and three reviews passed without noticing, because the review checklist
inherited the same blind spot. Treat that as evidence for how quietly a flag
becomes permanent configuration, not as an argument that it does not matter.

### 7.2 An experiment has three exits, not one

"It worked" does not imply "make it the default". Classify each flag before
retiring it:

| Outcome | When | Result |
|---|---|---|
| **Default** | Strictly better; nobody would choose the old behavior | Off path deleted, flag deleted |
| **Setting** | A real preference — screen height, working style | Becomes a durable `[ui]` key with a `/`-command; flag deleted |
| **Deleted** | Did not earn its complexity | Everything deleted, new goldens included |

`state-band` was the obvious candidate for **Setting** — a pinned band versus
the inline rail is a tradeoff against terminal height. It was nevertheless
**decided as Default on 2026-08-22**, before implementation, which is the point
at which such a call is cheap. The consequence is deliberate and constrains
Phase 6: there is no fallback layout to keep the band honest, so the band must
answer for narrow and short terminals itself rather than deferring to the rail.

The cost being accepted, from the design study: the band occupies 3–9 live-tail
rows against the inline rail's 1–3, and degrades rather than holding at 20
columns. On a 24-row terminal a long approval band plus a composer is most of
the screen. Phase 6 owns that problem; "the user can switch back" is not
available as an answer.

The general rule this decision applied still stands for future flags: classify
before implementing. A flag classified as Setting should be built as a durable
`/`-command variant behind the experiment and have its flag retired the day it
lands, rather than letting muscle memory form around an experiment name.

### 7.3 The retirement graveyard — the part that is not mechanical

When a flag is deleted, `Experiment::from_label` returns `None` for its label,
so a user who opted in early is greeted by:

```
! ignoring unknown UI experiment "phased-llm-live" from config.toml
  known: unified-pickers, state-band
```

They are scolded for having been an early adopter and told to remove something
that is now simply how Pluto works. Retirement must therefore be a *third*
classification outcome, not the absence of one:

```rust
/// A label that named a shipped experiment. Accepted and ignored: the behavior
/// it asked for is now unconditional, or moved to a durable setting. A config
/// that opted in early must not start reporting itself as a typo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetiredAs {
    /// The behavior is now unconditional.
    Default,
    /// The behavior moved to a durable setting, named here.
    Setting(&'static str),
    /// The experiment was removed; the old behavior is what remains.
    Withdrawn,
}

const RETIRED: &[(&str, RetiredAs)] = &[/* ("phased-llm-live", RetiredAs::Default) */];
```

Requirements:

- `Experiments::resolve` classifies a label into one of **three** outcomes —
  recognised, retired, unknown — and only the third is an `UnknownExperiment`.
  A retired label turns nothing on and is not an error.
- Its notice says what happened and what to do: "`phased-llm-live` is the
  default now — you can remove it from `[ui] experiments`", or for
  `Setting(name)`, names the setting that replaced it.
- Retired labels live in the array about a year, then go. Put the removal date
  in a comment beside each entry; a graveyard with no exit is the same bug one
  level up.
- Unknown-name behavior is unchanged.

### 7.4 The mechanical half

Per graduating flag, in one commit:

1. Delete the `if experiments.x()` branch at every gated site; keep the winner.
2. Delete the off-path identity tests (`*_off_renders_the_shipped_*`) — they
   now assert behavior that no longer exists.
3. Delete the superseded goldens (e.g. `budget-exhausted-40`) and rename the
   experiment's goldens to plain names — `terminal-block-budget-80` →
   `budget-stop-80`. It is no longer "the experimental one".
4. Remove the variant from `Experiment`, the field and getter from
   `Experiments`, and the flag's arm from the `prop_oneof` in
   `repaint_invariants` — the default arm now covers it.
5. Add the label to `RETIRED` with its outcome and removal date.
6. Update this document's Status block.

The compiler drives most of 1–4, because `Experiment` is matched exhaustively
everywhere. That is the payoff for the "classify once, match exhaustively" rule
in the Design contract.

### 7.5 Graduation criteria, written now

Written before there is a reason to fudge them. These belong as doc comments on
each `Experiment` variant, so the criterion sits beside the flag rather than in
a document someone has to remember to open:

- **`phased-llm-live`** → Default, once it has been the daily driver through a
  full session with a reasoning-heavy model *and* a genuinely slow provider.
  Delete if the reasoning window proves to be noise under `/activity compact`.
- **`terminal-blocks`** → Default, once a real budget stop and a real fault have
  each been seen in a live session. Both blocks are today only ever seen in
  tests, which is not the same as knowing they read correctly in anger.
- **`palette-groups`** → Default, once `unified-pickers` has consumed its hint
  vocabulary. That consumption *is* the evidence the vocabulary settled.
- **`unified-pickers`** → Default, once all five surfaces are on it and no
  surface needed an escape hatch.
- **`state-band`** → **Default. Decided 2026-08-22, before implementation.**
  It is not a preference: the pinned band replaces the inline rail rather than
  sitting beside it, so Phase 7 deletes the rail's live rendering at graduation
  instead of keeping both behind a switch. Graduates once it has held a long
  tool-heavy turn on a short terminal without the composer being pushed off
  screen. The cost this accepts is stated in 7.2.

### 7.6 Tests

- `a_retired_label_is_not_an_error` — resolves clean, no `UnknownExperiment`.
- `a_retired_label_turns_nothing_on` — it must not enable a same-named
  successor or anything else.
- `a_retired_label_explains_itself` — the notice names the outcome, and for
  `Setting(name)` names the setting.
- `an_unknown_label_is_still_an_error` — the graveyard must not swallow typos.
- Loop over `RETIRED` the way `default_enables_nothing` loops over
  `Experiment::ALL`; do not write per-entry asserts, or the next entry will be
  added without one.
- Verify these can fail, per `AGENTS.md`, and draw one mutation from the code.

### 7.7 Acceptance

The standard gate from §1.8. The graveyard change alone must move **no**
snapshot at all. A graduation commit *will* move snapshots, deliberately —
that is the one place in this plan where changing a golden is correct, and the
commit message must say which goldens died and why.

## Traps

1. **Test hermeticity.** `AGENTS.md` records that a mock-headless test broke by
   inheriting the developer's `$HOME`. `PLUTO_UI_EXPERIMENTS` is the same bug
   with a new name. All three harnesses must scrub it:
   - `pluto-cli/tests/support/mock_llm.rs:274` — add
     `.env_remove("PLUTO_UI_EXPERIMENTS")` beside the existing `.env` calls.
   - `pluto-cli/tests/support/mod.rs:270` — the tmux command string sets
     `HOME=… PLUTO_TEST_API_KEY=…` inline; add `PLUTO_UI_EXPERIMENTS=` (empty,
     which per 1.1 means "none") to that prefix.
   - Any unit test that sets the variable must restore it; prefer passing the
     value to `resolve` directly and not touching the process environment at
     all. `std::env::set_var` is `unsafe` in this edition and the tests run in
     parallel — a test that mutates the process environment is a flake.
2. **No `env::var` below `main`.** The `rg` check in 1.8 is the guard.
3. **Framework boundary.** Nothing about experiments enters `pluto-tui`.
4. **`#[allow(dead_code)]` is not available to you.** Every variant registered
   in Phase 1 has a reader — either a real one (Phase 2) or the `ALL` loop in
   the tests. If a variant would otherwise be dead, that is a sign it should be
   registered in its own phase instead, not silenced.
5. **A proptest failure writes** `pluto-cli/proptest-regressions/ui/mod.txt`.
   Commit it if it records a real defect; delete it if it came from a
   deliberate mutation in 2.6.
6. **Do not add a `/experiments` command.** The absence of a picker is a
   deliberate design decision (1.2): experiments are edited by hand so they
   cannot silently become permanent product configuration.

## Review checklist

What the review checked, in order. Phase 1 and Phase 2 were not submitted as
separate changes in this implementation; that process requirement remains a
known deviation from the original plan.

1. No pre-existing `.snap` modified.
2. `rg -n 'PLUTO_UI_EXPERIMENTS' pluto-cli/src` returns exactly one hit.
3. `Experiment::from_label` is the only string comparison; no `==` on an
   experiment name anywhere else.
4. Unknown names: typed error, collected not fatal, recognised names beside
   them still applied, and visible in the TUI rather than only in the log.
5. `env` replaces config; `PLUTO_UI_EXPERIMENTS=` turns everything off.
6. `Experiments` is swept by `repaint_invariants`, and the heavy pass was
   actually run — with output.
7. All three test harnesses scrub the variable.
8. `apply_config` telescoping chain collapsed, both call sites updated.
9. No catch-all `_` arm added to any `LiveContent` match.
10. Phase 2: the off-path identity test exists, the mutation report is real and
    includes a mutation drawn from the code rather than from §2.6's list, and
    the profiling decision is stated rather than skipped.
