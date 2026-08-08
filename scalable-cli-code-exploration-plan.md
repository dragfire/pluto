# Scalable Code Exploration Engine for a CLI Agent

## 1. Objective

Build a repository exploration system for a CLI coding agent that can scale from small repositories to very large monorepos without requiring a complete global code index, global call graph, or full-repository RAG database.

The central design principle is:

> **Never compute global precision when the agent only needs local precision.**

The system should help the agent answer:

- Where should I look?
- Which files and symbols are relevant?
- How are the relevant symbols connected?
- Which callers, tests, packages, APIs, or services may be affected?
- What changed after an edit?
- What should be inspected next?

The system should improve over a traditional:

```text
glob
→ grep
→ open files
→ reason
```

workflow while keeping `glob`, `grep`, and direct file reads as first-class tools.

---

# 2. Core Design

Do **not** build a static global "repomap" containing the entire repository.

Instead, build a **lazy code exploration engine**:

```text
discover
→ narrow
→ parse
→ resolve
→ expand
→ cache
```

The global system maintains only coarse repository knowledge.

Precise knowledge is constructed locally and on demand for the task being solved.

---

# 3. High-Level Architecture

```text
                        ┌──────────────────┐
                        │      Agent       │
                        └────────┬─────────┘
                                 │
                                 ▼
                     ┌─────────────────────┐
                     │ Exploration Planner │
                     └──────────┬──────────┘
                                │
          ┌─────────────────────┼─────────────────────┐
          ▼                     ▼                     ▼
   Coarse Router          Exact Search          Build Metadata
   docs/packages          rg / filenames        targets/deps
   ownership              identifiers           ownership
          │                     │                     │
          └─────────────────────┼─────────────────────┘
                                ▼
                      Candidate working set
                                │
                                ▼
                    ┌──────────────────────┐
                    │ Lazy Code Analyzer   │
                    │ AST / symbols / refs │
                    └──────────┬───────────┘
                               │
                               ▼
                       Task-local graph
                               │
                               ▼
                         Agent reads code
```

Another useful view:

```text
                        ┌──────────────┐
                        │ CLI Agent    │
                        └──────┬───────┘
                               │
                        Exploration API
                               │
                ┌──────────────┼───────────────┐
                │              │               │
                ▼              ▼               ▼
           Repo Router      Search Engine    Code Reader
                │              │
       ┌────────┴──────┐       │
       ▼               ▼       ▼
 Build Graph       Semantic   ripgrep
 Package Map        Catalog   symbol search
 Ownership
       │                       │
       └────────────┬──────────┘
                    ▼
             Lazy Resolver
                    │
             ┌──────┴──────┐
             ▼             ▼
          AST Cache    Language tools
                         LSP/SCIP/etc.
             │             │
             └──────┬──────┘
                    ▼
             Task-local Graph
                    │
                    ▼
             Working Memory Map
```

---

# 4. What Not to Build

Avoid making these architectural dependencies:

```text
central vector DB containing the whole repo
central permanent call graph
global LLM-generated repo summary tree
global precomputed symbol relationship database
```

They may become optional accelerators later, but the core system should not depend on them.

The system must still function when:

- no semantic index exists,
- no global call graph exists,
- a branch has just changed,
- many files are dirty,
- generated code appears,
- some languages have incomplete static resolution.

---

# 5. Agent-Facing API

Keep the interface small.

The agent should not need to know about AST caches, Git blob hashes, parser versions, or indexing internals.

Initial API:

```ts
type Scope = {
  paths?: string[]
  packages?: string[]
}

search({
  query: string,
  scope?: Scope,
  limit?: number
}): SearchResult[]

inspect({
  entity: EntityRef
}): EntityInfo

references({
  symbol: EntityRef,
  scope?: Scope
}): Reference[]

neighbors({
  entity: EntityRef,
  relations?: RelationType[],
  depth?: number
}): GraphFragment

read({
  entity: EntityRef
}): SourceContent
```

The agent may still retain conventional tools:

```text
glob(pattern)
grep(pattern, scope?)
read_file(path, range?)
```

Recommended behavior:

```text
search      → discovery
inspect     → structure
references  → inbound usage
neighbors   → local graph expansion
read        → actual source
grep        → exact textual verification
glob        → path discovery
```

---

# 6. Stable Entity References

Do not pass symbols around as raw names only.

Use stable references:

```ts
type EntityRef =
  | {
      type: "file"
      repoPath: string
      blobHash: string
    }
  | {
      type: "symbol"
      repoPath: string
      blobHash: string
      symbolKey: string
    }
  | {
      type: "package"
      packageId: string
    }
```

Example symbol keys:

```text
class:RefundProcessor
method:RefundProcessor.process
function:validateRefund
interface:PaymentProvider
```

A search result might look like:

```json
{
  "entity": {
    "type": "symbol",
    "repoPath": "payments/refund_processor.go",
    "blobHash": "24fac...",
    "symbolKey": "method:RefundProcessor.Process"
  },
  "score": 0.91,
  "reason": "Processes refund requests and writes ledger records"
}
```

Do not use line numbers as identity.

Line numbers are display metadata only.

---

# 7. Content-Addressed Parser Cache

This is the foundational scalability mechanism.

For each source file:

```text
source file
    ↓
hash contents
    ↓
┌───────────────┐
│ artifact cache│
└───────┬───────┘
        │ miss
        ▼
      parse
        ↓
BlobArtifact
```

Use a content hash such as SHA-256.

Do not key parsed artifacts by repository path.

Example:

```text
branch A: foo.ts → blob 8fc21
branch B: foo.ts → blob 8fc21
branch C: copied/foo.ts → blob 8fc21
```

All three can reuse the same parsed artifact.

Suggested data type:

```ts
interface BlobArtifact {
  hash: string
  language: string
  parserVersion: string

  symbols: SymbolDefinition[]
  imports: Import[]
  exports: Export[]
  references: RawReference[]
  inheritance: InheritanceEdge[]
}
```

Example:

```json
{
  "hash": "24fac...",
  "language": "typescript",
  "symbols": [
    {
      "key": "class:RefundProcessor",
      "kind": "class",
      "start": 410,
      "end": 2031
    },
    {
      "key": "method:RefundProcessor.process",
      "kind": "method",
      "start": 623,
      "end": 1422
    }
  ],
  "imports": [
    {
      "source": "./ledger",
      "names": ["LedgerClient"]
    }
  ]
}
```

Store byte offsets or parser ranges.

Derive line/column data when presenting results.

---

# 8. Language Analyzer Interface

Hide parser implementation details behind a language-neutral interface.

```ts
interface LanguageAnalyzer {
  supports(path: string): boolean

  analyze(
    path: string,
    content: Buffer
  ): BlobArtifact
}
```

Potential implementations:

```text
TypeScriptAnalyzer
GoAnalyzer
PythonAnalyzer
RustAnalyzer
JavaAnalyzer
```

For V0, support one language well instead of several languages poorly.

Tree-sitter is a reasonable starting parser.

Higher-quality language-specific tools such as LSP or SCIP can be introduced later.

---

# 9. Separate Parsed Facts from Resolved Relationships

This is a critical architectural distinction.

Parsing a file gives stable local facts:

```text
payments/refund.ts

defines:
  RefundService
  RefundService.execute

imports:
  LedgerWriter
  PaymentRepository

references:
  payment.id
  ledger.write
```

A relationship such as:

```text
RefundService.execute
        calls
LedgerWriter.write
```

requires resolution.

Resolution can depend on:

```text
workspace configuration
tsconfig
build targets
import aliases
generated code
branch
language semantics
plugins
reflection
```

Therefore:

- cache parsed facts aggressively,
- resolve relationships lazily,
- cache resolved relationships only when useful,
- attach confidence and provenance to derived edges.

---

# 10. Do Not Build the Complete Call Graph

For V0, capture:

```text
definitions
imports
exports
identifier references
inheritance
```

Do not attempt perfect global call resolution.

A request such as:

```text
references(RefundProcessor.process)
```

can be implemented lazily:

```text
1. identify declaration
2. determine likely dependent scope
3. exact-search candidate references
4. parse matching files if needed
5. eliminate AST-invalid matches
6. resolve what can be resolved
7. return references with confidence
```

This already provides much more signal than raw grep.

---

# 11. Coarse Global Repository Catalog

The global layer should remain shallow.

Maintain data such as:

```text
RepoCatalog
├── packages
├── build targets
├── directories
├── ownership
├── languages
├── package dependencies
├── public APIs
└── documentation summaries
```

Example:

```json
{
  "package": "//payments/refunds",
  "path": "services/payments/refunds",
  "description": "Refund orchestration and payment reversal",
  "dependencies": [
    "//payments/core",
    "//ledger/client"
  ],
  "owners": ["payments-platform"],
  "languages": ["go"]
}
```

The global catalog answers:

> Where should I start looking?

It should not attempt to answer:

> What exactly calls this method?

---

# 12. Package and Workspace Discovery

Before adding RAG, detect repository boundaries automatically.

Look for:

```text
package.json
go.mod
Cargo.toml
BUILD
BUILD.bazel
pom.xml
build.gradle
pyproject.toml
WORKSPACE
nx.json
pnpm-workspace.yaml
```

Represent them as:

```ts
interface Package {
  id: string
  root: string
  language?: string

  dependencies: string[]
  files?: number

  metadata: Record<string, unknown>
}
```

The initial repository map can simply be:

```text
repository
├── package
│   ├── paths
│   ├── dependencies
│   └── metadata
├── package
└── package
```

No LLM is required for this layer.

---

# 13. Use Existing Build Graphs

For large monorepos, build metadata is often more valuable than trying to infer architecture from source.

Potential systems:

```text
Bazel
Buck
Pants
Nx
Gradle
Cargo workspaces
Go modules
pnpm
Turborepo
```

Example:

```text
//checkout/api
     │
     ├──── //payments/client
     ├──── //identity/session
     └──── //catalog/client
```

Use this graph for:

- scope narrowing,
- dependency traversal,
- reverse-dependency estimation,
- reference search boundaries,
- impact analysis.

---

# 14. Search Is a Router, Not a Giant Fan-Out

Every `search()` call should **not** execute every retrieval system.

The search layer should choose the cheapest likely strategy.

Examples:

```text
search("RefundProcessor")
    ↓
identifier-like query
    ↓
symbol lookup + exact lexical search
```

```text
search("*.proto")
    ↓
path/glob lookup
```

```text
search("RETRY_MAX_ATTEMPTS")
    ↓
exact lexical search
```

```text
search("where failed refunds get retried")
    ↓
natural-language routing
    ↓
package/file summaries + lexical search
```

A simple deterministic classifier is enough initially:

```ts
function classify(q: string): SearchIntent {
  if (looksLikePathOrGlob(q)) return "path";
  if (looksLikeIdentifier(q)) return "symbol";
  if (looksLikeExactLiteral(q)) return "lexical";
  return "conceptual";
}
```

Do not add a mandatory classifier LLM in V0.

---

# 15. Progressive Search Widening

Search should prefer the smallest useful scope.

If the current task already concerns:

```text
//payments/refunds
//ledger/client
```

then:

```text
search("idempotency")
```

should first search those scopes.

Only widen when results are weak:

```text
current working set
    ↓ weak
current packages
    ↓ weak
dependency neighborhood
    ↓ weak
global package catalog
    ↓ weak
repo-wide exact search
```

This is the key scaling behavior.

The caller can still override:

```ts
search({
  query: "RetryPolicy",
  scope: "global",
  mode: "exact"
})
```

but automatic progressive widening should be the default.

---

# 16. Search Ranking

Start simple.

For generic searches:

```text
score =
  lexical       × 0.40
+ symbol         × 0.25
+ package        × 0.20
+ structural     × 0.15
```

For identifier-looking queries:

```text
symbol         × 0.60
lexical        × 0.30
structural     × 0.10
```

For natural-language queries:

```text
semantic       × 0.45
package        × 0.25
lexical        × 0.20
structural     × 0.10
```

The exact weights are not important initially.

The important architectural choice is federated retrieval with progressive widening.

---

# 17. Search Results Should Explain Why

Bad result:

```text
0.89 payments/refund_processor.go
0.82 payments/refund_worker.go
```

Better:

```text
1. RefundProcessor.Process
   payments/refund_processor.go:83

   Why:
   - exact match: refund
   - package purpose matches refund processing
   - referenced by RefundWorker

2. RefundWorker.Run
   payments/refund_worker.go:31

   Why:
   - semantic match: retries failed refunds
   - references RefundProcessor
```

Suggested result structure:

```ts
interface SearchResult {
  entity: EntityRef
  score: number

  evidence: {
    lexical?: number
    semantic?: number
    structural?: number
    package?: number
  }

  reason: string
}
```

This helps the agent decide what to inspect next.

---

# 18. Semantic Retrieval / RAG

RAG should not replace grep or structural indexing.

Its main role is:

> Find which subsystem, package, file, or important symbol is conceptually relevant.

Do not initially embed every code chunk.

Prefer embeddings for:

```text
package summaries
target summaries
README/docs
API descriptions
file summaries
important public symbols
```

Example package summary:

```text
//payments/refunds

Handles asynchronous and synchronous refunds.
Coordinates payment-provider reversal and ledger updates.

Primary entry points:
- RefundProcessor.Process
- RefundEventConsumer.Handle
```

This is useful for queries such as:

```text
where are failed payment reversals handled?
```

Once the correct subsystem is found, switch to structural and lexical retrieval.

---

# 19. Optional LLM Exploration Planner

Do not use an LLM classifier on every search.

Use deterministic routing first.

An LLM planner may be useful only for ambiguous architecture-level queries such as:

```text
Find where we compensate an order after inventory reservation succeeds
but payment authorization fails.
```

An LLM planner could generate search hypotheses:

```text
concepts:
- order compensation
- inventory reservation
- payment authorization failure

possible terms:
- rollback
- compensate
- saga
- cancelReservation
- payment_failed

likely scopes:
- checkout
- orders
- inventory
- payments
```

The normal search system then executes those hypotheses.

Architecture:

```text
Search Router
- deterministic
- cheap
- runs on every search

Exploration Planner
- optional LLM
- expensive
- invoked only when ambiguity remains
```

For V0, build **no classifier LLM**.

---

# 20. Task-Scoped Exploration Session

Every user request should create an exploration session.

```ts
interface ExplorationSession {
  id: string
  query: string

  scopes: ScopeCandidate[]
  entities: Map<EntityId, DiscoveredEntity>
  edges: GraphEdge[]
  evidence: Evidence[]
  frontier: FrontierCandidate[]

  budget: ExplorationBudget
}
```

Example budget:

```ts
interface ExplorationBudget {
  maxSearches: number
  maxFilesParsed: number
  maxFilesRead: number
  maxGraphNodes: number
  maxSourceBytes: number
}
```

The task state evolves rather than producing disconnected search calls.

---

# 21. Frontier-Based Exploration

Model task exploration as a bounded search problem.

Each discovered candidate can have:

```ts
interface Candidate {
  entity: EntityRef
  relevance: number
  confidence: number
  explorationCost: number
}
```

A rough priority function:

```text
priority =
    relevance
  × confidence
  ÷ exploration_cost
```

Example:

```text
RefundProcessor.Process        relevance .94
LedgerClient.WriteRefund       relevance .89
RefundController.Refund        relevance .71
OldRefundMigration             relevance .33
```

Expand the highest-value candidates first.

```text
          discovered
              │
              ▼
       ┌───────────────┐
       │   frontier    │
       └───────┬───────┘
               │
         highest value
               │
               ▼
             expand
               │
        ┌──────┴───────┐
        ▼              ▼
     callers         callees
        │              │
        └──────┬───────┘
               ▼
         new candidates
```

This prevents graph explosion.

---

# 22. Strict Exploration Budgets

Each task should have bounded exploration.

Example:

```text
max packages explored:       20
max files parsed:           300
max symbols considered:    3000
max graph expansions:       100
max source tokens loaded: 50000
```

Do not turn these into immediate hard failures.

If evidence is insufficient, widen deliberately.

```text
scope radius 1
    ↓ insufficient evidence
scope radius 2
    ↓
adjacent build targets
    ↓
broader package search
```

---

# 23. Task-Local Graph

Do not maintain a complete graph for the repository.

Build only the graph needed by the current task.

Example:

```text
                   RefundEventConsumer.Handle
                             │
                             ▼
                    RefundProcessor.Process
                       │            │
                       ▼            ▼
                PaymentGateway    LedgerClient
                                     │
                                     ▼
                              WriteRefundEntry
```

Another task can have a completely different graph.

---

# 24. Relationship Types

Do not force every architectural relationship into a function-call graph.

Support typed edges:

```text
calls
imports
implements
publishes
subscribes
http_client
http_handler
rpc_client
rpc_server
reads_table
writes_table
build_dep
owns
tests
```

Example:

```text
UI.checkout()
     │
     │ HTTP POST /checkout
     ▼
CheckoutHandler
     │
     │ publishes payment.created
     ▼
PaymentConsumer
```

These architectural edges are often more valuable than attempting one universal call graph.

---

# 25. Edge Confidence and Provenance

Represent uncertainty explicitly.

```ts
interface GraphEdge {
  from: EntityRef
  to: EntityRef
  type: RelationType
  confidence: number
  source: string
}
```

Examples:

```text
RefundService → LedgerWriter

type: calls
confidence: 1.0
source: compiler_index
```

```text
DynamicHandler → PaymentPlugin

type: may_call
confidence: 0.55
source: static_heuristic
```

The agent can then:

```text
high-confidence edge
→ follow directly

low-confidence edge
→ grep/read before relying on it
```

This is especially useful for dynamic languages and plugin-heavy systems.

---

# 26. Working Memory Map

The agent should not carry the entire repository map in its context.

Maintain a compact task-specific map.

Example:

```text
CURRENT EXPLORATION

Task:
Investigate duplicate ledger writes during refunds.

Relevant packages:
- //payments/refunds
- //ledger/client

Confirmed path:
RefundEventConsumer.Handle
→ RefundProcessor.Process
→ LedgerClient.WriteRefund

Potential second path:
RefundRetryWorker.Run
→ RefundProcessor.Process

Open questions:
- Can both consumers process the same refund ID?
- Is WriteRefund idempotent?

Evidence:
refund_consumer.go:41-69
refund_processor.go:81-144
retry_worker.go:22-58
```

This is the effective "repomap":

> the map of the repository relevant to this task.

---

# 27. CLI Lifecycle When the User Submits a Prompt

The full lifecycle:

```text
User prompt
   │
   ▼
┌─────────────────────────────┐
│ 1. Create task session      │
│ - capture prompt            │
│ - capture repo HEAD         │
│ - capture dirty files       │
│ - initialize budgets        │
└──────────────┬──────────────┘
               │
               ▼
┌─────────────────────────────┐
│ 2. Understand task          │
│ identifier lookup?          │
│ bug investigation?          │
│ implementation task?        │
│ architecture question?      │
└──────────────┬──────────────┘
               │
               ▼
┌─────────────────────────────┐
│ 3. Coarse repo routing      │
│ package/build graph         │
│ filenames                   │
│ docs/package summaries      │
│ exact grep when useful      │
└──────────────┬──────────────┘
               │
               ▼
        Candidate scopes
               │
               ▼
┌─────────────────────────────┐
│ 4. Search inside scopes     │
│ lexical                     │
│ symbols                     │
│ semantic when useful        │
└──────────────┬──────────────┘
               │
               ▼
        Candidate entities
               │
               ▼
┌─────────────────────────────┐
│ 5. Lazy analysis            │
│ hash candidate files        │
│ reuse AST cache             │
│ parse cache misses only     │
└──────────────┬──────────────┘
               │
               ▼
┌─────────────────────────────┐
│ 6. Build task-local graph   │
│ imports/references          │
│ callers/callees as needed   │
│ tests/service/API edges     │
└──────────────┬──────────────┘
               │
               ▼
┌─────────────────────────────┐
│ 7. Build working memory     │
│ relevant scopes             │
│ confirmed paths             │
│ hypotheses                  │
│ unresolved questions        │
│ evidence                    │
└──────────────┬──────────────┘
               │
               ▼
┌─────────────────────────────┐
│ 8. Agent chooses next move  │
└──────────────┬──────────────┘
               │
       ┌───────┼─────────┐
       ▼       ▼         ▼
    search   inspect    read
       │       │         │
       └───────┼─────────┘
               │
               ▼
       update task graph
               │
               ▼
       enough evidence?
          │          │
         no         yes
          │          │
          └──loop────┘
                     │
                     ▼
┌─────────────────────────────┐
│ 9. Plan code change         │
│ affected symbols            │
│ callers                     │
│ tests                       │
└──────────────┬──────────────┘
               │
               ▼
┌─────────────────────────────┐
│ 10. Edit files              │
│ changed files become        │
│ working-tree overlay        │
└──────────────┬──────────────┘
               │
               ▼
┌─────────────────────────────┐
│ 11. Incremental refresh     │
│ hash changed files          │
│ parse changed blobs only    │
│ invalidate local relations  │
│ refresh task graph          │
└──────────────┬──────────────┘
               │
               ▼
┌─────────────────────────────┐
│ 12. Validate                │
│ tests                       │
│ typecheck                   │
│ lint                        │
│ impacted callers            │
└──────────────┬──────────────┘
               │
          validation fails?
             │       │
            yes      no
             │       │
             └─loop──┘
                     │
                     ▼
┌─────────────────────────────┐
│ 13. Respond to user         │
│ what changed                │
│ why                         │
│ files affected              │
│ validation results          │
└─────────────────────────────┘
```

Simplified mental model:

```text
              ┌───────────────┐
              │  USER PROMPT  │
              └───────┬───────┘
                      ▼
                  ROUTE
                      │
                      ▼
                  DISCOVER
                      │
                      ▼
                   INSPECT
                      │
                      ▼
                    READ
                      │
                      ▼
                   REASON
                      │
             ┌────────┴────────┐
             │                 │
       need more context?    enough?
             │                 │
             ▼                 ▼
           EXPAND             EDIT
             │                 │
             └───────┐         ▼
                     │      VALIDATE
                     │         │
                     │    problem found?
                     │      │       │
                     └──────┘       no
                                    │
                                    ▼
                                  DONE
```

---

# 28. Example Task Lifecycle

User prompt:

```text
Fix duplicate ledger entries when refunds are retried.
```

Create:

```ts
TaskSession {
  prompt: "Fix duplicate ledger entries when refunds are retried.",

  repoState: {
    head: "abc123",
    dirtyFiles: []
  },

  budget: {
    searches: 30,
    filesParsed: 250,
    filesRead: 40,
    sourceTokens: 50_000
  },

  workingSet: [],
  graph: [],
  evidence: []
}
```

First agent action:

```text
search("refund retry ledger")
```

Possible search engine work:

```text
package routing
filename/path matching
symbol lookup
lexical search
ranking
```

Possible result:

```text
1. RefundWorker.Run
   //payments/refunds
   Retry worker for failed refund processing.

2. RefundProcessor.Process
   //payments/refunds
   Coordinates provider refund and ledger recording.

3. LedgerClient.WriteRefund
   //ledger/client
   Writes refund transaction to the ledger.
```

Then:

```text
inspect(RefundWorker.Run)
inspect(RefundProcessor.Process)
```

Possible result:

```text
RefundWorker.Run
payments/refunds/refund_worker.go:31-72

References:
  RefundProcessor.Process
  RetryPolicy.ShouldRetry

Consumes:
  refund.failed

Relevant fields:
  refund.ID
  attempt
```

Only then does the agent request actual source:

```text
read(RefundWorker.Run)
```

The working map becomes:

```text
TASK
Duplicate ledger entries during refund retry

SCOPE
//payments/refunds
//ledger/client

CONFIRMED
RefundWorker.Run
    → RefundProcessor.Process
        → LedgerClient.WriteRefund

POSSIBLE ISSUE
RefundProcessor performs ledger write on both
initial attempt and retry.

UNKNOWN
Whether LedgerClient.WriteRefund is idempotent.

EVIDENCE
refund_worker.go:31-72
refund_processor.go:83-147
```

Then:

```text
inspect(LedgerClient.WriteRefund)
```

The investigation expands only where evidence requires it.

---

# 29. File Update Lifecycle

When a file changes:

```text
file changed
    ↓
detect change
    ↓
hash file
    ↓
reuse artifact if hash already known
    ↓
otherwise reparse changed blob
    ↓
invalidate affected local resolutions
    ↓
refresh task graph
```

Do not rebuild the repository.

---

# 30. Agent Edits

If the agent itself edits:

```text
src/auth/session.ts
```

the runtime already knows exactly which path became dirty.

Mark it dirty:

```text
edit_file(...)
    ↓
mark_dirty(path)
```

Do not immediately reindex if another edit is likely.

Reparse lazily when the map is queried again.

This supports:

```text
edit
edit
edit
   ↓
inspect/references
   ↓
reparse dirty files once
```

---

# 31. Working Tree as an Overlay

Model repository state as:

```text
base Git commit
    +
dirty working tree overlay
```

Example:

```text
HEAD abc123
    │
    ├── foo.ts → blob A
    ├── bar.ts → blob B
    └── baz.ts → blob C

working tree
    └── bar.ts → blob D
```

Current view:

```text
foo = A
bar = D
baz = C
```

Cached artifacts for A and C remain valid.

Only D needs new analysis.

---

# 32. Git Operations

For:

```text
git checkout feature-x
```

or:

```text
git pull
```

avoid a complete rebuild.

Use Git changes or content hashes to identify affected files:

```text
git diff --name-only OLD_HEAD NEW_HEAD
```

Then update only changed paths.

Content-addressed artifacts can be reused across branches.

---

# 33. Cache Layers

Use several caches with different lifetimes.

```text
L1 — Blob cache
AST results
content-addressed
long-lived

L2 — Resolution cache
symbol/import resolution
revision + build configuration scoped

L3 — Search cache
query and scope results
revision scoped

L4 — Exploration cache
task-specific graph
short-lived
```

Conceptually:

```text
                 persistent
                     ▲
                     │
              blob AST cache
                     │
             resolution cache
                     │
              search results
                     │
               task graph
                     ▼
                 ephemeral
```

---

# 34. Storage for V0

SQLite is sufficient initially.

Suggested schema:

```sql
CREATE TABLE blobs (
    hash TEXT NOT NULL,
    language TEXT NOT NULL,
    parser_version TEXT NOT NULL,
    artifact BLOB NOT NULL,

    PRIMARY KEY(hash, parser_version)
);

CREATE TABLE paths (
    path TEXT PRIMARY KEY,
    blob_hash TEXT NOT NULL
);

CREATE TABLE packages (
    id TEXT PRIMARY KEY,
    root TEXT NOT NULL,
    metadata BLOB
);

CREATE TABLE package_dependencies (
    source TEXT NOT NULL,
    target TEXT NOT NULL,

    PRIMARY KEY(source, target)
);
```

Optional semantic data later:

```sql
CREATE TABLE summaries (
    entity_id TEXT PRIMARY KEY,
    source_hash TEXT NOT NULL,
    summary TEXT NOT NULL,
    embedding BLOB
);
```

Keep the transient task graph in memory initially.

Serialize task traces separately for debugging and benchmarking.

---

# 35. Exploration Traces

Record every retrieval decision.

Example:

```json
{
  "operation": "search",
  "query": "refund retry",
  "scope": "//payments/refunds",
  "returned": 14,
  "selected": [
    "RefundWorker.Run",
    "RefundProcessor.Process"
  ]
}
```

Capture:

```text
user query
searches issued
search scopes
returned results
selected results
files inspected
files read
graph expansions
files edited
tests executed
final outcome
```

This is essential for evaluating whether the engine is actually better than `grep + glob`.

---

# 36. Benchmark Against the Existing Agent

Do not assume the new architecture wins.

Create a baseline using 20–50 realistic coding tasks.

Compare:

| Metric | Existing grep/glob agent | Exploration engine |
|---|---:|---:|
| Tool calls | | |
| Search calls | | |
| Files searched | | |
| Files opened | | |
| Source tokens loaded | | |
| Time to first relevant file | | |
| Relevant file in top 3 | | |
| Task success rate | | |
| Validation success | | |

Especially track:

```text
irrelevant source tokens / task
```

The exploration architecture should substantially reduce this metric.

---

# 37. Scaling Strategy for Large Monorepos

The system scales by hierarchical narrowing:

```text
monorepo
  ↓
workspace/package/service boundaries
  ↓
candidate packages
  ↓
candidate files
  ↓
candidate symbols
  ↓
task-local relationships
```

Never materialize the deepest level globally.

Use progressive expansion:

```text
Level 0
repo/build/package metadata

Level 1
packages / targets

Level 2
files in selected packages

Level 3
symbols in selected files

Level 4
references / callers / callees around selected symbols
```

Level 4 should remain task-local.

---

# 38. Why This Scales Better Than Global RAG

A global RAG system can become expensive because it requires:

- indexing enormous numbers of chunks,
- embedding constant code churn,
- keeping vector data synchronized,
- dealing with branch divergence,
- resolving duplicate or generated code,
- retrieving semantically similar but structurally irrelevant code.

The proposed system uses RAG only as a routing layer.

Precise navigation is performed with:

```text
build graph
symbol data
AST facts
grep
lazy resolution
direct source reads
```

---

# 39. Why This Scales Better Than a Global Call Graph

A permanent global call graph becomes problematic because:

- relationships may depend on build configuration,
- dynamic languages are difficult to resolve,
- reflection/plugins/RPC break normal call semantics,
- edits invalidate many derived relationships,
- branch changes require expensive synchronization.

Instead:

```text
parsed facts
    +
bounded search
    +
lazy relationship resolution
    =
task-local graph
```

---

# 40. Relationship to Grep

Grep remains essential.

Use it for:

```text
exact identifiers
constants
error strings
config keys
feature flags
file references
candidate reference discovery
```

The new system should make grep more useful by narrowing its scope.

Example:

```text
semantic/package routing
        ↓
likely packages
        ↓
rg exact terms
        ↓
AST-filter matches
        ↓
resolve relationships
```

The goal is not to replace grep.

The goal is to stop using blind repo-wide grep as the only discovery mechanism.

---

# 41. V0 Scope

A good V0 should prove:

> Given an unfamiliar repository and a natural-language task, `search → inspect → references` can get the agent to the correct 3–5 source files without maintaining a global code graph.

V0 should include:

1. content hashing,
2. parser artifact cache,
3. package/workspace discovery,
4. one strong language analyzer,
5. exact + symbol hybrid search,
6. `inspect()`,
7. lazy `references()`,
8. exploration sessions,
9. budgets,
10. trace logging,
11. integration with the CLI agent,
12. benchmark against the current grep/glob workflow.

V0 should **not** require:

```text
global embeddings
global call graph
LLM search classifier
full multi-language resolution
distributed storage
remote indexing service
```

---

# 42. Implementation Order

## Phase 1 — Repository Model

Build:

- repository state abstraction,
- Git HEAD tracking,
- dirty working tree overlay,
- path → content hash mapping,
- package/workspace discovery.

Deliverable:

```text
repo.open()
repo.packages()
repo.changedFiles()
repo.currentBlob(path)
```

---

## Phase 2 — Blob Artifact Cache

Build:

- content hashing,
- SQLite blob cache,
- language analyzer interface,
- Tree-sitter integration,
- symbol/import/reference extraction.

Deliverable:

```text
analyze(path)
→ BlobArtifact
```

with cache reuse across paths and branches.

---

## Phase 3 — Search V0

Build:

- query heuristics,
- path search,
- exact lexical search,
- symbol search,
- progressive scope widening,
- ranked result merging,
- result explanations.

Deliverable:

```text
search(query, scope?)
```

No embeddings required.

---

## Phase 4 — Inspect

Build compact structural inspection.

Example:

```text
inspect(RefundWorker.Run)

file:
  refund_worker.go

imports:
  ...

references:
  RefundProcessor.Process
  RetryPolicy.ShouldRetry

related tests:
  ...
```

Deliverable:

```text
inspect(entity)
```

---

## Phase 5 — Lazy References

Implement:

```text
references(symbol)
```

using:

```text
likely scope
→ lexical candidate search
→ parse candidates
→ AST filter
→ partial resolution
→ confidence-ranked result
```

Do not build a complete reference database.

---

## Phase 6 — Exploration Session

Add:

- task state,
- frontier,
- evidence,
- budgets,
- working memory map,
- exploration trace.

Deliverable:

```text
TaskSession
```

that survives across agent tool calls.

---

## Phase 7 — CLI Agent Integration

Teach the agent:

```text
1. search before broad repository exploration
2. inspect before reading large files
3. use references/neighbors for impact discovery
4. read source before editing
5. refresh affected relationships after edits
6. inspect related tests/callers before completion
```

Example system guidance:

```text
Before broad repository searches:

1. Use search for conceptual or symbol lookup.
2. Use inspect to understand candidate entities.
3. Use references/neighbors to inspect relationships.
4. Use grep for exact textual verification.
5. Read source before modifying it.
6. After changing a public symbol, inspect callers and related tests.
```

---

## Phase 8 — Benchmark

Run the same task suite with:

```text
A. current glob/grep agent
B. exploration engine agent
```

Measure:

- success,
- tool usage,
- source token usage,
- latency,
- irrelevant file reads,
- search quality,
- validation failures.

Only proceed to semantic RAG when data suggests routing quality is insufficient.

---

## Phase 9 — Semantic Package Routing

Add summaries for:

```text
packages
build targets
important files
public APIs
important symbols
```

Generate summaries from:

```text
README
manifest
top-level filenames
exports
major symbols
dependency list
```

Then embed summaries.

Use semantic retrieval primarily for natural-language package routing.

---

## Phase 10 — Advanced Resolution

Add higher-quality relationships only where measurements justify them.

Possible additions:

```text
SCIP
LSP
compiler indexes
RPC schema analysis
HTTP route/client matching
event publisher/subscriber matching
database access analysis
test relationships
```

---

# 43. Suggested Internal Modules

```text
repo/
  state
  git
  workspace
  packages

analysis/
  analyzer
  tree_sitter
  languages/
  artifacts

cache/
  blob_cache
  resolution_cache
  search_cache

search/
  router
  lexical
  symbols
  package_search
  ranking
  widening

graph/
  resolver
  relations
  confidence
  task_graph

session/
  exploration_session
  frontier
  budgets
  evidence
  working_map
  trace

semantic/
  summaries
  embeddings
  semantic_search

agent/
  tools
  integration
  prompt_policy

benchmark/
  tasks
  runner
  metrics
  reports
```

---

# 44. Initial Tool Contract Example

```ts
interface Explorer {
  search(input: {
    query: string
    scope?: Scope
    limit?: number
  }): Promise<SearchResult[]>

  inspect(input: {
    entity: EntityRef
  }): Promise<EntityInfo>

  references(input: {
    symbol: EntityRef
    scope?: Scope
  }): Promise<Reference[]>

  neighbors(input: {
    entity: EntityRef
    relations?: RelationType[]
    depth?: number
  }): Promise<GraphFragment>

  read(input: {
    entity: EntityRef
  }): Promise<SourceContent>
}
```

---

# 45. Search Router V0

Pseudo-code:

```ts
async function search(
  session: ExplorationSession,
  query: string,
  requestedScope?: Scope
): Promise<SearchResult[]> {
  const intent = classify(query)

  const scopes = chooseInitialScopes(
    session,
    requestedScope
  )

  for (const scope of progressiveScopes(scopes)) {
    const results = await executeStrategy(
      intent,
      query,
      scope
    )

    const ranked = rank(results)

    if (isGoodEnough(ranked)) {
      return ranked
    }
  }

  return []
}
```

The key behavior is:

```text
cheap first
narrow first
stop early
widen only as needed
```

---

# 46. Example Search Strategy

Identifier:

```text
RefundProcessor
```

Strategy:

```text
symbol cache
→ exact rg
→ current package
→ dependency neighborhood
→ global fallback
```

Natural language:

```text
where failed refunds get retried
```

Strategy:

```text
current task scope
→ package metadata/summaries
→ lexical terms such as refund/retry/failed
→ rank
→ widen if weak
```

Path query:

```text
*.proto
```

Strategy:

```text
filesystem/package metadata
```

Literal:

```text
RETRY_MAX_ATTEMPTS
```

Strategy:

```text
exact rg
```

---

# 47. Example `references()` V0

Pseudo-code:

```ts
async function references(
  symbol: EntityRef,
  session: ExplorationSession
): Promise<Reference[]> {
  const declaration = await inspect(symbol)

  const searchScopes =
    inferLikelyDependents(declaration.package)

  const candidates =
    await lexicalSearch(
      declaration.name,
      searchScopes
    )

  const parsed =
    await parseCandidateFiles(candidates)

  const refs =
    filterAstReferences(
      parsed,
      declaration
    )

  return rankByResolutionConfidence(refs)
}
```

Later, better compiler or language-server resolution can replace portions of this without changing the agent-facing API.

---

# 48. Handling Tests and Validation

Tests are first-class graph evidence.

After edits:

```text
run targeted tests
     ↓
failure
     ↓
extract failing symbol/file
     ↓
add to exploration frontier
     ↓
inspect/read
     ↓
modify
```

Example:

```text
go test //payments/refunds

FAIL:
TestRefundRetry

refund_processor_test.go:188
```

The failing test becomes a high-priority node in the working set.

---

# 49. Success Criteria

The architecture is working if, compared with the existing agent, it consistently:

- reaches the relevant subsystem faster,
- opens fewer irrelevant files,
- loads fewer source tokens,
- makes fewer broad searches,
- identifies impacted callers/tests more reliably,
- remains useful after edits and branch changes,
- does not require full-repository indexing,
- continues to work in very large monorepos.

The strongest proof is not retrieval quality by itself.

The strongest proof is improved end-to-end coding task performance.

---

# 50. Key Design Principles

1. **Coarse globally, precise locally.**
2. **Parse blobs, not paths.**
3. **Cache facts; resolve relationships lazily.**
4. **Never require a complete global call graph.**
5. **Keep grep and glob as first-class tools.**
6. **Use build/package graphs whenever available.**
7. **Use semantic retrieval primarily for routing.**
8. **Use deterministic search routing before LLM classification.**
9. **Progressively widen search instead of searching globally by default.**
10. **Represent confidence and provenance on derived relationships.**
11. **Treat the working tree as an overlay over a Git revision.**
12. **Maintain a task-specific working memory map.**
13. **Bound every exploration with explicit budgets.**
14. **Trace every exploration decision.**
15. **Benchmark against the current grep/glob agent before adding complexity.**

---

# 51. Recommended First Milestone

Implement a single-language prototype that supports:

```text
open repo
→ discover packages
→ hash files
→ parse lazily
→ search
→ inspect
→ references
→ read
```

Then integrate it with the CLI agent.

The milestone succeeds when:

> Given a natural-language task in an unfamiliar repository, the agent can identify the correct 3–5 source files with materially fewer broad searches and irrelevant source reads than the current glob/grep workflow.

Only after that should semantic package summaries, embeddings, richer graph relationships, or an optional LLM exploration planner be added.
