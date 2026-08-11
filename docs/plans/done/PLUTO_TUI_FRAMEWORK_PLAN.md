# Iteration 2 — `pluto-tui` as a real TUI framework

## Status

Implemented on 2026-08-10. The shipped `View` uses generic parameters rather
than associated `State`/`Extra` types because Pluto's render environment
borrows application state and a registry with a per-frame lifetime; expressing
that environment as an associated type would require a GAT. Static dispatch,
the two-parameter boundary, and the no-registry composition invariant are
preserved. The acceptance application is `pluto-tui/examples/todo.rs`.

> Successor to the extraction plan (iteration 1, now executing in
> `/Users/devajitasem/dev/worktrees/pluto-feat-pluto_tui_refactor`, verified
> behaviour-preserving: 362 tests before and after, 67 goldens byte-identical).
> Line numbers below were read from that worktree, **not** from `master`.
> Iteration 1 must land before this starts.

---

## 1. Context

Iteration 1 moved the rendering machinery into `pluto-tui` and proved the
boundary: no `pluto-engine` dependency, no `Screen` reference. But `pluto-tui`
still cannot be used to build a *different* TUI, because the pieces that decide
**what gets drawn and how events are handled** stayed in `pluto-cli`, welded to
`Screen`.

This iteration makes `pluto-tui` a framework a second application could adopt.
The user asked for this to be TDD-driven, and it is the right call here: unlike
iteration 1 (a relocation, where "nothing changed" was the correctness property
and goldens were the right gate), this iteration introduces **genuinely new
behaviour** — generic abstractions with no existing test coverage. Red test
first, per step.

**Acceptance is not "it compiles."** It is a second, non-Pluto application built
on `pluto-tui` — see §6. Without that, genericity is asserted, not demonstrated.

---

## 2. The four couplings, in order of difficulty

### 2.1 `View` / `Behavior` are typed on `Screen` — *easy, and not the real problem*

```rust
// pluto-cli/src/ui/components/mod.rs:102-112
pub trait View { fn render(&self, ctx: &mut ViewContext); }
pub trait Behavior {
    fn handle(&self, key: Key, screen: &mut Screen, registry: &CommandRegistry) -> Vec<UiEffect>;
}
```

Nine impls total: `View` for `AgentPickerView`, `ModelPickerView`, `PaletteView`,
`StatusView`, `TranscriptView`, `InputView`, `ApprovalView`; `Behavior` for
`PaletteBehavior` (`components/palette.rs:196`), `InputBehavior`
(`components/input.rs:97`). Small surface — associated types handle it.

### 2.2 `ViewContext` mixes framework protocol with Pluto policy — *subtle*

```rust
// components/mod.rs:36-54
pub struct ViewContext<'a> {
    pub screen: &'a Screen,              // app state
    pub registry: &'a CommandRegistry,   // app env
    pub width: u16, pub theme: &'a Theme,
    pub lines: Vec<RenderLine>,
    pub input_caret_column: usize,       // FRAMEWORK protocol (caret render-out)
    pub cement_live_separator: bool,     // PLUTO POLICY, leaked into the framework
}
```

`input_caret_column` is written by `components/input.rs:31` and read by
`view/layout.rs:118,124` to derive the terminal caret. Any TUI with an editable
field needs this — it is framework.

`cement_live_separator` is written by `components/transcript.rs:88` and read by
`view/layout.rs:106` to suppress a duplicate spacer above the composer. That is
a Pluto transcript rule with no meaning in another app. It must not survive into
`pluto-tui` as a named field.

### 2.3 `layout_impl` **is** the framework's missing abstraction — *the real work*

`pluto-cli/src/ui/view/layout.rs:47-130` is a ~90-line hardcoded composition:
fullscreen-overlay early return, then transcript, then a three-way
approval/overlay/palette precedence chain, then the conditional input spacer,
then caret derivation. Every line of it is Pluto policy — except the
first and last, which are framework (`ViewContext::new`, `derive_caret` →
`Frame`).

A framework must own the **frame-assembly protocol** (accumulate lines → derive
caret → build `Frame`) and let the app own **which views run in what order**.
Do not invent a declarative "layout DSL" or a view registry; the existing
imperative composition is clearer and the AGENTS.md note on `components/mod.rs`
("deliberately no registry or dynamic dispatch") is correct and should hold.

### 2.4 `UiEvent` / `UiEffect` name engine types — *mechanical*

`contract.rs:11` `UiEvent::Agent(AgentEvent)`, plus `UiEffect::ResolveApproval`
and `RequestModelSwitch` carrying `pluto_engine` types. `Reducer` already has
associated `Event`/`Effect`, so only the concrete enums need parameterising.

---

## 3. Target design

Two type parameters, one defaulted. Resist adding a third.

```rust
// pluto-tui/src/view.rs
pub struct ViewContext<'a, S, X = ()> {
    pub state: &'a S,          // app state (Pluto: ViewEnv<'a> { screen, registry })
    pub width: u16,
    pub theme: &'a Theme,
    pub lines: Vec<RenderLine>,
    /// Caret render-out. `Some` iff a view claimed the caret this frame; the
    /// column on the view's *last wrapped row*, not the prefix width.
    pub caret_column: Option<u16>,
    /// App-owned render-out. Pluto carries its cement-separator flag here so
    /// transcript policy stays out of the framework.
    pub extra: X,
}

pub trait View {
    type State;
    type Extra;
    fn render(&self, ctx: &mut ViewContext<'_, Self::State, Self::Extra>);
}

pub trait Behavior {
    type State;
    type Env;
    type Effect;
    fn handle(&self, key: Key, state: &mut Self::State, env: &Self::Env) -> Vec<Self::Effect>;
}

// pluto-tui/src/contract.rs
pub enum UiEvent<A> { Key(Key), Paste(String), Resize { width: u16, height: u16 }, Tick, App(A) }
```

Pluto then sets `type State = ViewEnv<'a>` (a struct holding `&Screen` +
`&CommandRegistry`) and `type Extra = TranscriptHints`, and defines
`enum PlutoEvent { Agent(AgentEvent), Command(UiCommand) }` so
`UiEvent<PlutoEvent>` replaces today's enum. `UiEffect` stays wholly in
`pluto-cli` — the framework never names an effect.

Also moving into `pluto-tui`: `derive_caret` (`view/layout.rs:124`) — pure
geometry over `&[RenderLine]` — and a `FrameBuilder::finish(ctx) -> Frame` that
performs the accumulate→caret→`Frame` step that every app repeats.

**Staying in `pluto-cli`, deliberately:** the entire composition body of
`layout_impl`, `needs_input_spacer` (`view/layout.rs:147`), the overlay
precedence chain, and `Screen` (81 `pub fn`s — it is Pluto's model, not a
framework concern). `Region` also stays a closed enum: `Cement`/`Live` encode
the framework's scrollback contract, and `driver.rs` matches on
`Region::Cement` for the append-once watermark. Making it open would require a
trait and break exhaustive matching for no gain.

---

## 4. TDD sequence

Each step: **write the failing test in `pluto-tui` first**, against a fake app
state that is not `Screen`. That constraint is what makes the test meaningful —
a test written against `Screen` proves nothing about genericity.

Add to `pluto-tui/src/lib.rs`:

```rust
#[cfg(test)]
mod fake {
    /// A deliberately non-Pluto app state. If a framework change cannot be
    /// tested against this, the change is not generic.
    pub struct Counter { pub value: i64, pub editing: String }
}
```

| # | Red test (in `pluto-tui`) | Then make it pass |
|---|---|---|
| 1 | `view_context_accumulates_lines_for_a_non_screen_state` — build `ViewContext<Counter>`, push lines, assert order/regions | Introduce generic `ViewContext<S, X>`; `pluto-cli` sets `S = ViewEnv<'a>, X = TranscriptHints` |
| 2 | `a_view_claims_the_caret_and_others_leave_it_none` | `caret_column: Option<u16>` replaces `input_caret_column: usize`; port `components/input.rs:31` |
| 3 | `derive_caret_places_the_caret_on_the_last_wrapped_row` — widths 1/20/80, wide chars | Move `derive_caret` from `view/layout.rs:124` |
| 4 | `frame_builder_assembles_lines_caret_and_live_height` | `FrameBuilder::finish`; `layout_impl` calls it instead of hand-building `Frame` |
| 5 | `behavior_mutates_a_non_screen_state_and_returns_app_effects` | Generic `Behavior` with assoc. `State`/`Env`/`Effect`; port both impls |
| 6 | `ui_event_carries_an_app_event_the_framework_never_names` | `UiEvent<A>`; `pluto-cli` defines `PlutoEvent`, updates `state.rs:212-336` dispatch |
| 7 | `a_reducer_over_a_non_screen_state_round_trips_key_to_effect` | Wire `Reducer` + generic `UiEvent` end-to-end over `Counter` |

**Boundary invariant to assert after every step** (this is the regression gate
that iteration 1's test-count check plays here):

```
grep -rn 'Screen\|CommandRegistry\|cement_live_separator' pluto-tui/src   # must be empty
```

The three Pluto nouns must never appear in the framework crate. Add this as a
CI grep, not a code comment — iteration 1 showed a compiling, passing build can
still be silently wrong.

---

## 5. Ordering and risk

Steps 1–4 touch rendering and are covered by the 67 goldens, which **must stay
byte-identical throughout**. A golden diff means a policy leak, not a snapshot
to accept. Steps 5–7 touch the reducer and are covered by `state.rs`'s unit
tests and `benches/allocations.rs` (which drives `UiState` as a `Reducer` and
will fail to compile if the trait shape changes — treat that as a useful
tripwire, not an annoyance).

Do steps 1–4 as one PR and 5–7 as a second. They are independent: the render
path and the event path meet only at `UiState`.

Highest risk is step 2. `cement_live_separator` must move to `ctx.extra`, and
`needs_input_spacer` (`view/layout.rs:147`) reads it — get this wrong and you
get a spurious blank row above the composer, which the `40`-wide goldens catch
and the `120`-wide ones may not. Run the full width matrix.

---

## 6. Acceptance: a second application

The only honest proof. Add `pluto-tui/examples/todo.rs` — a ~200-line todo-list
TUI: scrollable cemented list, an editable composer, a filter palette, a status
line. It must:

- use only `pluto-tui`'s public API — no `pluto-cli` dependency, no `Screen`;
- define its own state struct, its own event enum, its own effect enum;
- run against `VirtualTerminal` in a test asserting its rendered rows, so it is
  a **test**, not a demo that rots.

If writing it requires reaching for something `pluto-tui` does not export, that
missing piece is the actual remaining coupling — add it to the framework rather
than working around it in the example.

---

## 7. Verification

```bash
cargo test -p pluto-tui --all-features      # includes the todo example's test
cargo test -p pluto-cli                     # 296 lib tests, 67 goldens unchanged
git status --porcelain pluto-cli/src/ui/snapshots/   # MUST be empty at every step
cargo check -p pluto-cli --all-targets      # benches, incl. allocations.rs Reducer use
cargo clippy -p pluto-cli -p pluto-tui --all-targets -- -D warnings
cargo fmt --check
grep -rn 'Screen\|CommandRegistry\|cement_live_separator' pluto-tui/src   # must be empty
cargo bench -p pluto-cli --bench renderers -- --baseline pre
```

**Profiling gate (AGENTS.md), read carefully — unlike iteration 1, this one is
not automatically exempt.** Generic `ViewContext<S, X>` is monomorphised, so no
dynamic dispatch is added, but step 5's `Behavior::Effect` changes a production
API the profilers use, and `benches/allocations.rs` measures allocation on the
key path that steps 5–7 rewrite. Required: re-run `allocations.rs` and
`renderers.rs` against a pre-iteration baseline and report the deltas. If
`ctx.extra` introduces a per-frame allocation where a `bool` used to sit, that
is a regression to fix, not to accept — keep `Extra: Default` and cheap.

Manual pass: streaming markdown, tool call + approval, palette filter, `/model`,
`/agent`, theme switch, narrow→wide→narrow resize, `/clear`.

Per AGENTS.md, any bug found via a golden or manual repro gets a **named** test
in `pluto-cli/src/ui/mod.rs::regression_seeds`.

---

## 8. Honest assessment

Bigger and riskier than iteration 1: that was a relocation with a "nothing
changed" oracle; this changes real abstractions and the goldens can only prove
Pluto still renders identically — they cannot prove the framework is usable by
anyone else. That gap is exactly what §6 exists to close, and the plan is not
done without it.

Expect 2–3 days. Steps 1–4 are mechanical once the `ViewContext` shape is
settled; step 5's `Behavior` associated types will ripple through
`state.rs:280,315,322`; the todo example will surface two or three missing
exports and is where the real design feedback comes from.

**What you will still not have:** a general TUI toolkit. `pluto-tui` will remain
an *inline, scrollback-cementing* renderer — `Region::{Cement, Live}` and the
append-once watermark are a strong opinion about how a TUI relates to terminal
scrollback. That opinion is the crate's value, not a limitation to engineer
away. Do not let the todo example pressure you into a full-screen alternate-
buffer mode; if it needs one, that is a separate crate.
