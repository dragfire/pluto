# 11 — Advanced Resolution (conditional)

**Source doc:** §24, §25, §42 Phase 10 · **Depends on:** 09 · **Status: DO NOT BUILD** until 09's
diagnosis names *resolution* as the failure mode

## Entry gate

Build this only if 09's traces show: **`explore_search` finds the right file, but `explore_references`
misses real callers or reports them at confidence too low to act on.** That is resolution failure.

§42 Phase 10 states the rule: *"Add higher-quality relationships only where measurements justify
them."* Each section below is independently gated — pick the one 09's evidence points at, ship it,
re-measure. Do not build the menu.

---

## Option A — `rust-analyzer` via LSP

**Gate:** references miss callers that a compiler-aware tool would find — generic instantiation,
trait dispatch, re-exports, macro-generated call sites.

The highest-value option for a Rust-only V0 and, awkwardly, also the highest-cost. `rust-analyzer`
resolves what tree-sitter structurally cannot.

The costs are real and must be stated before starting:

- **Cold start.** `rust-analyzer` indexes a workspace in tens of seconds to minutes. An agent that
  must wait for it has lost the latency argument the engine was built to win.
- **Memory.** Gigabytes on a large workspace, alongside the agent.
- **A second lifecycle** — process supervision, crash recovery, version skew against the toolchain,
  and a `Cargo.toml` that must actually build. Half-configured workspaces are common and must degrade,
  not fail.

Design accordingly:

- **Strictly an accelerator.** The tree-sitter path stays primary. LSP is queried opportunistically;
  if it is not ready, the answer is the tree-sitter answer with its existing confidence. This
  preserves §25's model — a `compiler_index` provenance at confidence 1.0, a `static_heuristic` at
  0.55 — and it is precisely the shape §25 anticipates.
- **Start warming in the background on first explore call**, never block on it.
- **Cache LSP answers in the L2 resolution cache** (revision-scoped, in-memory), never in the
  content-addressed artifact cache — LSP answers depend on the whole workspace, not on one file's
  bytes. Conflating those lifetimes is how a content-addressed cache starts lying.
- **Bounded queries.** A hard timeout per request, and a circuit breaker that disables LSP for the
  session after repeated failures.

**Prototype before committing.** Measure cold-start and steady-state memory on pluto and on a large
workspace, and measure the reference-recall delta over 09's labeled data. If the recall delta is
small, this is a lot of operational complexity for little gain.

### SCIP as an alternative

If a SCIP index already exists in CI, consuming it is far cheaper than running a language server:
static file, no process, no memory. Read-only and possibly stale, which is fine — it is an accelerator
whose provenance says exactly that. **Prefer this over LSP wherever a CI-produced index exists.**

---

## Option B — architectural edges (§24)

**Gate:** tasks fail because relevant code is connected by something other than a function call —
an HTTP route, a channel, an event.

§24's argument is that these edges are often more valuable than a universal call graph:

```
UI.checkout()
     │ HTTP POST /checkout
     ▼
CheckoutHandler
     │ publishes payment.created
     ▼
PaymentConsumer
```

Candidates, each independently gated:

| Edge | Detection | Confidence |
|---|---|---|
| `http_handler` / `http_client` | route macros/attributes matched to client call sites by literal path | 0.6–0.8 |
| `publishes` / `subscribes` | topic string literals matched across producer and consumer | 0.5–0.7 |
| `rpc_client` / `rpc_server` | generated service traits matched to impls | 0.8 |
| `reads_table` / `writes_table` | SQL literals and query-builder calls | 0.5 |
| `tests` | already emitted in 06 at low confidence; upgrade with framework knowledge | 0.9 |

These are framework-specific and inherently heuristic. **Confidence and provenance are mandatory**
(§25) — an over-confident wrong `http_handler` edge sends the agent to the wrong service and is worse
than emitting nothing. Every detector ships with a fixture proving both its true positives and its
known false positives.

Order by what the repo actually contains. For pluto specifically, most of these do not apply — which
is itself a reason this option probably loses to Option A here, and a reason to check the target
repository before picking.

---

## Option C — multi-language analyzers

**Gate:** the engine wins on Rust tasks and loses on non-Rust ones — which 09 will show if the
`wildcard-matching-ts/` tasks underperform.

The cheapest of the three, and the most mechanical: 04's `LanguageAnalyzer` trait and
`AnalyzerRegistry` exist precisely so this is a new implementation rather than a refactor. Per
language: a tree-sitter grammar, a query file, a symbol-key convention, and its own visibility rules
for 06's `infer_likely_dependents` — that last part is the real work, since TypeScript's module
semantics and Go's package-level export rules narrow scope very differently from Rust's.

Add languages **one at a time, each behind its own measurement.** §8's warning holds at every step:
one language well beats several poorly.

---

## Sequencing

Do not build all three. 09's diagnosis picks one:

```
references miss real callers          → A (SCIP if available, else LSP)
relevant code connected non-locally   → B, narrowed to the edges the repo has
Rust wins, other languages lose       → C, one language
```

Ship it, re-run 09, re-diagnose. Each option is a full cycle, not a checklist item.

## Verification (whichever is built)

1. **Recall delta on labeled data** — against 09's hand-labeled references. This is the number that
   justifies the work; measure it before writing production code, on a prototype.
2. **Confidence calibration** — reported confidence tracks measured correctness; nothing wrong
   exceeds its band. Update 06's table with real numbers.
3. **Degradation** — the tool absent, crashed, timing out, or version-skewed: the engine works,
   provenance reflects the fallback, no user-visible failure.
4. **Latency and memory** — recorded against CROSS-CUTTING §8's budgets. An accelerator that breaks
   the latency budget is not an accelerator.
5. **Re-gate** — full 09 comparison. Same bar.

## Out of scope

No global call graph, ever. §39 lists why one is a bad foundation: relationships depend on build
configuration, dynamic dispatch resists resolution, edits invalidate large derived sets, and branch
changes force expensive synchronization. Everything here stays lazy, bounded, and task-local.
