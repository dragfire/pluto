# Exploration Engine — Program Overview

Implementation plans for `scalable-cli-code-exploration-plan.md`, sequenced and grounded in pluto's
actual code. Read this first; each numbered document is independently executable.

| # | Document | Source doc phase | Gate to enter |
|---|---|---|---|
| 01 | [Baseline benchmark](01-baseline-benchmark.md) | §42 Phase 8 (moved first) | — |
| 02 | [Repository model](02-repository-model.md) | Phase 1 | 01 produces a baseline |
| 03 | [Artifact cache](03-artifact-cache.md) | Phase 2 | 02 lands |
| 04 | [Rust analyzer](04-rust-analyzer.md) | Phase 2 | 03 lands |
| 05 | [Search](05-search.md) | Phase 3 | 04 lands |
| 06 | [Inspect & references](06-inspect-and-references.md) | Phases 4–5 | 05 lands |
| 07 | [Exploration session](07-exploration-session.md) | Phase 6 | 06 lands |
| 08 | [Agent integration](08-agent-integration.md) | Phase 7 | 07 lands |
| 09 | [Evaluation gate](09-evaluation-gate.md) | Phase 8 | 08 lands |
| 10 | [Semantic routing](10-semantic-routing.md) | Phase 9 | **09 says routing is the bottleneck** |
| 11 | [Advanced resolution](11-advanced-resolution.md) | Phase 10 | **09 says resolution is the bottleneck** |
| — | [Cross-cutting concerns](CROSS-CUTTING.md) | — | applies throughout |

Documents 10 and 11 are conditional by design. The source document is emphatic that they are
accelerators, not foundations (§4, §18, §38), and 09 is the measurement that decides whether either
is worth building.

---

## The one-paragraph version

Build `pluto-explore`, a crate that answers "where should I look?" without indexing the repository.
It maintains coarse global knowledge (packages, dependency edges) and constructs precise knowledge
lazily, per task, from a content-addressed cache of parsed files. It exposes five operations —
`search`, `inspect`, `references`, `neighbors`, `read` — to the agent as tools alongside the existing
`search_files`/`read_file`, and is measured against them.

## Locked decisions

| Decision | Choice | Rationale |
|---|---|---|
| First milestone | Baseline benchmark | §36/§49 require it; also the cheapest artifact that can kill the project early |
| V0 language | Rust only | §8; pluto is a Rust workspace and can dogfood; `tree-sitter-rust` already vendored in `repomap` |
| Crate layout | New `pluto-explore`; retire `repomap` | `repomap` is dead code implementing the global-map approach §4 argues against |
| Dependency direction | `pluto-cli → pluto-engine → pluto-explore` | keeps the graph acyclic — see below |
| Tool location | `pluto-engine/src/tools/explore/` | the `Tool` trait lives in pluto-engine; explore tools must too |
| Cache location | `ProjectDirs::cache_dir()`, machine-global | content-addressed artifacts are branch- and worktree-independent (§7); a per-workspace cache would throw that away |

### Why the tools do not live in `pluto-explore`

`Tool` and `ExecutionContext` are defined in `pluto-engine/src/tools/mod.rs`. If explore tools lived
in `pluto-explore`, that crate would need `pluto-engine` for the trait, while `pluto-engine` needs
`pluto-explore` for the engine — a cycle. So:

```
pluto-explore     pure engine. Knows nothing about tools, agents, or LLMs.
                  Testable standalone against fixture repos.
      ▲
      │
pluto-engine      owns Tool/ExecutionContext; wraps the engine in tools/explore/*.
      ▲
      │
pluto-cli         constructs ExecutionContext (bootstrap.rs:100, headless.rs:215).
```

This also keeps `pluto-explore` benchmarkable and fuzzable without spinning up an agent.

---

## Sequencing rationale

The source document's Phase 8 (benchmark) is moved to first. Its own §36 opens with *"Do not assume
the new architecture wins"*, and every later phase's design should be informed by where the current
agent actually loses. Building 02–08 first and measuring afterwards means discovering the answer
after spending the budget.

02→04 is strict: the analyzer needs the cache, which needs stable blob identity, which needs the repo
model. 05→07 is strict for the same reason. 08 is last because tool descriptions and system-prompt
guidance can only be written once the tools' real behavior is known.

## Risk register

| Risk | Severity | Mitigation |
|---|---|---|
| The engine doesn't beat grep, after 6 phases of work | High | 01 first; 09 is a real gate with pre-committed criteria |
| Cache invalidation bugs serve stale symbols after an edit | High | Content-addressing makes staleness structurally impossible for artifacts; the only invalidation risk is the stat-cache, which is fail-safe by design (02) |
| Tree-sitter query drift silently changes output | Medium | `ANALYZER_REVISION` participates in the cache key (04) |
| New tools confuse the model into using them badly | Medium | 08 ships dark, then opt-in; 09 measures |
| Cache DB grows without bound | Medium | LRU eviction with a size budget (03) |
| `pluto-explore` re-implements `search_files` badly | Medium | 05 explicitly does not touch `search_files`; duplication is accepted and scoped |
| Scope creep into multi-language | Medium | The `LanguageAnalyzer` trait exists from 04, but only `RustAnalyzer` is registered until 09 passes |

## Definition of done for the program

From §41 and §51, restated as a measurable claim:

> On the 01 task suite, the exploration-engine variant reaches the ground-truth files with materially
> fewer irrelevant source bytes loaded than the baseline variant, at no worse task success rate,
> without maintaining a global index.

09 defines "materially" as a pre-committed number before the comparison is run.
