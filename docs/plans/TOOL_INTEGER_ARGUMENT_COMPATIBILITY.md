# Tool integer argument compatibility

## Status

**Change A implemented.** Change B remains planned, not started and not yet
budgeted. Reported with Qwen3.8-Flash via OpenRouter.

`max = MAX_DEPTH` binds the schema to the constant `execute` checks, so the two
cannot drift — the plan hedged on whether the attribute would take a path
rather than a literal, and it does. The predicted mechanic held: `minimum: 1`
replaced the `minimum: 0` from `unsigned_impl!` rather than duplicating it.

Split into two changes with different evidence bars. **Change A** — advertise
the bounds `max_depth` actually enforces — is a correctness fix to what we put
on the wire and ships on its own. **Change B** — accept a stringified integer —
is lenient model input and is gated on benchmark evidence, per
`tests/evals/edit_file/README.md`. A only touches what we *claim*; B widens what
we *accept*.

They address different defects. A does **not** explain the quoted integers and
is not a candidate fix for them: nothing about a missing `maximum` causes a
model to emit `"2"` instead of `2`. A ships because the schema is wrong, full
stop. A goes first so that B, if built, is measured against a correct schema
rather than a wrong one — that is sequencing for a clean baseline, not a
hypothesis that A fixes B's problem.

## Problem and evidence

### The advertised schema is wrong

This was not in the original report and is the more serious of the two findings.

`ListDirectoryArgs.max_depth` is `Option<usize>` (`fs/list.rs:37`) and the
schema is generated from that type (`fs/list.rs:66`). Traced through
schemars 1.2.1:

- `unsigned_impl!(usize => "integer", "uint")`
  (`schemars-1.2.1/src/json_schema_impls/primitives.rs:117`) emits
  `{"type": "integer", "format": "uint", "minimum": 0}`.
- `Option<T>` calls `allow_null` (`core.rs:22`), which — for a schema with no
  immediate subschema — appends to the type array
  (`_private/mod.rs:448`), giving `"type": ["integer", "null"]`.

So every model is told `max_depth` is **any integer ≥ 0, with no upper bound**,
while `execute` rejects `0` (`fs/list.rs:78`) and anything above `8`
(`fs/list.rs:81`). `format: "uint"` is a schemars name, not a JSON Schema
keyword, and carries no constraint for a consumer. The real bound lives only in
the doc comment at `fs/list.rs:34`.

That is a defect independent of any model's competence: a schema-driven or
constrained-decoding consumer cannot see the range, and we are advertising a
contract we do not honour.

### The reported failure

`list_directory` rejected `max_depth: "2"`, then `max_depth: "3"`, even after
the agent described the required integer type in prose. Omitting the field
succeeded. The intended operation is unambiguous, but strict deserialization
costs a failed call and another model turn.

`execute` deserializes the raw arguments before enforcing the depth range, so
the failure is a serde type error surfaced through
`ToolError::InvalidArguments` (`tools/mod.rs:252`), which carries the serde
message verbatim. The OpenAI-compatible adapter passes argument fragments to
`ToolCallAssembler::push_args` (`providers/utils.rs:235`), which concatenates
them without parsing or rewriting their JSON values. This establishes no local
number-to-string conversion in that path; it does not establish whether the
model or upstream provider introduced the string. The original raw response is
not available in the supplied report.

The retry with `"3"` after being told the type is the reason "improve the error
message" is not the fix.

No mechanism connects this to the schema defect above. A model that ignores an
explicit prose correction of the type is not one the presence of a `maximum`
keyword would have redirected, and OpenRouter does not constrain tool-call
decoding against the advertised schema for this model. Treat the two findings
as independent.

The failed `read_file("src/main.rs")` is separate: the file does not exist at
that workspace-relative path. Do not change path resolution to compensate.

### What this plan owes, and to whom

`tests/evals/edit_file/README.md` sets the bar for this class of change:

| Change | Justified by |
| --- | --- |
| Correctness fix | A reproduced defect, with a test that fails without it |
| Lenient model input | Benchmark evidence |

Change A is the first row. Change B is the second, and the original version of
this plan proposed shipping it on a single anecdote from one model on one
provider.

Two precedents argue against waiving that. The `fix/edit_tool` leniency sweep
measured **56% → 56%** failure for the weaker model — no improvement — and a
schema change intended to reduce null-filled calls made them worse (11 → 20)
and was reverted on that evidence. Separately, "Delimiter balance delta" was
**cut rather than kept on the argument that it was cheap**. "It's only a field
parser" is the same argument.

The harness exists (`tests/evals/edit_file/bench.sh`) but cannot measure this
tool without changes to its prompt and its scorer — see *The harness cannot
measure this yet*. B's evidence is therefore not free, and that cost is part of
B's price, not a footnote. The staged sequence below is built so the cheapest
step comes first and can kill B before the expensive ones are paid for.

## Change A — advertise the bounds we enforce

### Boundary

The tool owns its domain range. Today that range is stated twice — once in
prose for the model, once in `execute` for the runtime — and in neither place
that a schema consumer reads. Change A adds the third statement, in the schema,
and changes nothing about what is accepted at runtime.

### Contract

- Annotate `max_depth` with `#[schemars(range(min = 1, max = 8))]`, sourcing
  both bounds from `MAX_DEPTH` where the attribute permits a path rather than a
  literal; if it does not, assert the schema against `MAX_DEPTH` in a test so
  the two cannot drift.
- Verified mechanics, to be re-asserted in a test rather than trusted here:
  `add_length_or_range` (`schemars_derive-1.2.1/src/attr/validation.rs:79`)
  emits `minimum`/`maximum` through `insert_validation_property`, which fires
  for `"number"` when the schema `has_type("integer")`
  (`_private/mod.rs:341`), and `has_type` reads the array form
  (`schema.rs:381`) — so `["integer","null"]` matches. The insert is a plain
  `Map::insert`, so `minimum: 1` **replaces** the `minimum: 0` from
  `unsigned_impl!` rather than conflicting with it.
- Expected result: `{"type": ["integer","null"], "format": "uint",
  "minimum": 1, "maximum": 8}`. The field stays optional; `null` stays valid.
- Do not touch the doc comment at `fs/list.rs:34`. It already says "up to 8"
  and remains the prose statement of the same bound.
- Leave `format: "uint"` in place. Removing it is a separate question about
  every `usize` in every tool schema, not this change.

### Verification

- Assert the generated schema for `max_depth` exactly, including that
  `minimum` is `1` and not `0` — the overwrite is the mechanic most likely to
  break on a schemars bump.
- Assert the **provider-bound** schema, not just `schema_for!`: the value that
  reaches the outgoing request is what the model sees.
- Mutation: change `range(min = 1, max = 8)` to `range(min = 1)` and confirm
  the bound test fails. Change the domain check from `> MAX_DEPTH` to
  `>= MAX_DEPTH` and confirm the upper-bound execution test fails. Restore both.

Change A ships on these alone. No benchmark is owed for correcting a claim we
were making falsely.

## Change B — accept a stringified integer

### Gate

**The gate is a paired comparison, not a precondition on writing the code.**
An earlier draft said "do not implement B until a sweep justifies it," which
cannot work: the sweep that settles B has to run *with* B, so B must exist as a
candidate before the evidence can be collected. Build it on a branch, measure
it, then decide whether it ships.

Sequence:

1. **Baseline.** Sweep with Change A shipped and B absent, on a fixture that
   provably exercises the field. This is the comparison point, and the first
   run in this plan that can say anything about incidence at all. It is a paid
   run; there is no free version of it.
2. **Early exit — only on a run that actually exercised the field.** A zero is
   meaningful only if the trials called the tool *and* supplied the argument.
   A run with no `list_directory` calls, or one where every call took the
   default depth, produces the same zero as a run where the encoding never
   fails, and cannot be told apart from it without the four-state breakdown
   below. Absence of evidence closes nothing; record **insufficient evidence**
   and go to the targeted baseline.
3. **Candidate.** Implement B behind nothing — a normal branch, not a flag.
4. **Paired sweep.** Same fixture, model, request ceiling and sampling,
   A versus A+B.
   This is the `fix/edit_tool` methodology, and it is the only thing that
   distinguishes "the encoding error stopped appearing" from "the model failed
   the task the same amount either way," which is exactly what 56% → 56% was.
5. **Decide.** Ship or drop on the paired result.

**Model set: Qwen3.8-Flash via OpenRouter, alone.** It is the only model known
to exhibit the failure, so it is the only one whose result can confirm or fail
to reproduce the report. A second model answers a different question — how
widespread the encoding is — which is worth knowing only once B is otherwise
justified. Treat any broader set as optional follow-up, not part of this gate.

**Budget: cap requests, not just trials.** Trials are not a unit of spend. Each
trial runs an agent loop that retries, and a task the model cannot finish burns
the ceiling every time, so ten trials is an unpredictable bill unless the
ceiling is set deliberately.

`bench.sh` already takes `--max-requests` (default 30, `bench.sh:34`), passed
through as `--max-model-requests` (`bench.sh:298`) and recorded as
`max_model_requests` in the manifest. Pin it explicitly rather than inheriting
the default, and state the arithmetic before starting:

```
1 model x 10 trials x <max-requests> = per-sweep ceiling
x 2 sweeps (baseline, paired)        = total ceiling
```

At the default 30 that is 600 model requests for the full gate. **The pilot
needs its own ceiling on top of this**, expressed the same way — trials it may
burn across re-pilots, times `--max-requests` — because a pilot that keeps
failing to exercise the field re-runs indefinitely otherwise. Agree both
numbers, and the token cost they imply for the chosen model, before the first
live call. An open-ended "run it until something shows up" is how a leniency
with no measured effect gets bought anyway.

One harness gap to fix while pinning this: the manifest's `repro` string
(`bench.sh:277`) omits `--max-requests`, so replaying it silently reverts to
the default and reproduces a different budget than the run it claims to
reproduce.

**Trials: ten, chosen here.** The README's floor is *three* — "Three trials is
the floor for believing any difference; ten is what the sweeps below used"
(`README.md:38`). An earlier draft misattributed ten to the README as a floor.
Ten is this plan's minimum because the effect being measured is a per-call
encoding failure with a low base rate, not because the README demands it.

### The harness cannot measure this yet

Two blockers, both in `tests/evals/edit_file/bench.sh`. Neither is "fold in a
fixture," which is what an earlier draft claimed and was wrong about.

- **The prompt forbids the tool.** `bench.sh:113`: *"Work only with read_file
  and edit_file. Do not use shell commands, sed, or write_file."* A directory
  fixture will not cause a single `list_directory` call.
- **The scorer discards it.** `bench.sh:166`: `if name != "edit_file":
  continue`. Every counter — `calls`, `fails`, `args_fails`, `kinds` — is
  gated on `edit_file`. A `list_directory` argument rejection lands only as a
  bare tally in the `other` column, so `args_fails` **would read zero for
  exactly the failure this plan is about.**

Prerequisite work, and it is worth doing regardless of B's outcome:

- Make `score_run` tool-agnostic: record `calls`/`fails`/`args_fails` keyed by
  tool name rather than filtering to one.
- **Add a four-state breakdown per watched field**, because a bare count of
  stringified arguments cannot distinguish a passing run from an unexercised
  one. Per trial, per field:

  | State | Means |
  | --- | --- |
  | `int` | supplied as a JSON number — the encoding worked |
  | `str` | supplied as a string — the failure this plan is about |
  | `omitted` | tool called, field absent — says nothing either way |
  | `uncalled` | tool never invoked — the run did not test this |

  Only `int` versus `str` carries signal. `omitted` and `uncalled` are why a
  zero in the existing sweeps means nothing, and they must be visible in
  `results.tsv` rather than collapsed into the same column.

  This requires reading `tool_started`, which carries `args: String`
  (`headless.rs:130`). The current scorer inspects only `tool_result`
  (`bench.sh:162`), which has no arguments on it — so this is a new event
  branch, not a tweak to the existing one.

  **Keep it bounded to that.** A watched-field list, a JSON parse of
  `tool_started.args`, four counters. Not a general argument-shape analyser,
  not a schema validator, not per-field rejection taxonomies. The harness is
  measurement for one decision; it should not grow a second job.
- Add a fixture and prompt that genuinely require a deep `list_directory` —
  a task whose target files cannot be found without descending.
- The directory is named `tests/evals/edit_file/`. Either generalize it or add
  a sibling; do not quietly widen a tool-scoped harness while leaving the name
  asserting otherwise.

**The retained artifacts cannot be rescored.** The README's retention rule is
`manifest.json`, `results.tsv`, `verdicts.tsv`, and *"**Never retain
`events.jsonl`**"* — so no past run keeps the raw arguments a rescore would
need. Re-reading history is possible only against a run directory that still
happens to exist locally with its events log intact. If none does, that is
**insufficient evidence**, not a negative result.

This is real work, and it should be weighed against B's value before starting.
Note what it does *not* buy: a cheap kill. The earlier draft claimed the scorer
change alone could drop B by showing zero stringified arguments in the existing
`edit_file` sweeps — but that prompt forbids `list_directory` (`bench.sh:113`),
so those runs contain zero `max_depth` calls **by construction**. A guaranteed
zero is not a measurement. The cheapest honest kill is the targeted baseline,
and it costs a live run.

### What the sweep does and does not decide

**Corrected from an earlier draft, which conflated these.** Incidence on one
field decides whether that field is opted in. Cross-field incidence decides
*scope*, not worth:

| Evidence | Decides |
| --- | --- |
| Repeated stringified `max_depth`, and A+B beats A | Opt in `max_depth`. Sufficient on its own. |
| Same, across several fields | Opt in those fields, and the shared helper earns its generality |
| Stringified args appear but A+B does not beat A | Drop B. The model was failing for other reasons, as in `fix/edit_tool` |
| `max_depth` supplied as `int` every time, across ten clean trials | **"Not reproduced in this sample."** Not "the report was wrong." Ten trials on one fixture is a weak instrument against a low-base-rate encoding failure, and the reported failure came from a model and prompt this sweep may not include. Drop B as unjustified *on current evidence*, and say so in those words. |
| `omitted` or `uncalled` dominate | Insufficient evidence. The fixture did not exercise the field; fix the fixture, do not read the zero. |
| No sweep run at all | **"Not pursued at this cost."** A legitimate close, and the expected one if the budget above looks disproportionate to one field's parser. Record it as a spending decision, not a technical finding: the failure was reported and is unrefuted, and B stays available to whoever finds it worth the run. |

A single field failing repeatedly is a sufficient reason to fix that field. It
is not a weaker result than four fields failing — it is a narrower one.

Candidate fields, for scope if the evidence supports widening:

| Field | Location |
| --- | --- |
| `list_directory.max_depth` | `fs/list.rs:37` |
| `read_file.start_line` | `fs/read.rs:35` |
| `read_file.end_line` | `fs/read.rs:39` |
| `web_search.max_results` | `web_search.rs:1610` |

`web_search.max_results` needs its own semantic pass before any opt-in: it has
a configured default rather than a fixed range, so "absent" and "out of range"
mean different things there than they do for `max_depth`.

### Boundary

Keep the provider adapter responsible for protocol decoding and exact argument
assembly. Keep tool argument decoding responsible for accepted encodings, and
keep each tool responsible for domain validation and execution. The domain
field stays `Option<usize>` — no string-or-number union is carried into
execution.

The extension point is a field's explicit deserializer annotation. Do not
introduce generic numeric traits, a runtime registry, model-name switches, or
unused parser variants.

### One home for leniency, not two

The original plan put the new helper in `pluto-engine/src/tools/args.rs` while
`lenient_bool` and `unwrap_stringified_json` stayed in
`pluto-engine/src/tools/fs/edit/args.rs`, and called the latter "precedent, not
part of this refactor." That leaves the next author guessing which file a new
leniency belongs in — and this repo has already recorded that exact drift, in
`fs/edit/args.rs:167`:

> Shared by `edits` and `files` rather than written twice: the first version of
> this lived inline in `edits` only, and `files` … was left rejecting the shape
> its sibling accepted.

**Decision taken:** if B ships, move `lenient_bool` and
`unwrap_stringified_json` to `tools/args.rs` in the same patch and re-export or
re-path their `fs::edit` call sites. Both are `pub(super)` and used only within
`fs::edit`, so the move is mechanical. It is a move with no behavior change —
and that claim gets a `git diff` of the moved bodies in the PR, not a sentence
saying so.

### Contract

- Accept native unsigned integer JSON values within `usize`, as today.
- Additionally accept a decimal string, **trimmed of surrounding ASCII
  whitespace**, matching `0|[1-9][0-9]*`, using checked parsing.

  **Decision taken — this reverses the original plan's "no trimming".** The
  sibling leniency in the same crate does `text.trim().to_ascii_lowercase()`
  (`fs/edit/args.rs:148`), so without this a model that learned `edit_file`
  tolerates `" True "` gets refused by `list_directory` for `" 2 "`. Holding
  numbers stricter than booleans in the same argument layer is an
  inconsistency with no stated reason. Leading zeros, signs, decimal points,
  exponents, and non-ASCII digits stay rejected: those are different values or
  different types, not different whitespace.
- **`#[serde(default, deserialize_with = ...)]` — both, not just the second.**
  Attaching `deserialize_with` to an `Option` field costs serde's missing-field
  special case; the deserializer runs only when the key is present, so a
  missing `max_depth` becomes `missing field` instead of `None`. That would
  turn a compatibility fix into a regression on the most common call.
  `fs/edit/args.rs:30` is the correct shape to copy.
- Preserve omission and explicit `null` as `None`. Only these absent-value
  cases select the default depth of 1.
- Reject booleans, arrays, objects, malformed strings, negative values,
  floating-point representations, and overflow. Never clamp, truncate, round,
  reinterpret truthiness, or substitute a default for a decoding failure.
- Apply the existing domain bounds after decoding: both `0` and `"0"` fail;
  both `9` and `"9"` fail; both `8` and `"8"` succeed.
- Errors identify the field and the required encoding or range, through the
  existing `ToolError::InvalidArguments` boundary. No new public error family,
  and no raw argument object in errors or logs.
- **Do not widen the schema to advertise the string form.** The accept set
  stays deliberately wider than the advertised contract, as it already is for
  `edits`, `files`, and `replace_all`. Note that this is the fourth such site:
  each is individually defensible, and collectively they are an undocumented
  second protocol. That is the cost the benchmark gate is pricing.

## Alternatives

| Approach | Trade-off |
| --- | --- |
| Advertise the real bounds | **Taken as Change A.** Fixes a false claim about what we accept. Not a candidate fix for the quoted integers — no mechanism connects them. |
| Keep strict parsing and improve the retry error | The reported retry repeated the same encoding error after a prose correction, so a better message is not the lever. |
| Normalize all arguments from their JSON schemas | Broad reach, but risks changing legitimate strings and complicates unions, references, approval inspection, and error attribution. |
| Special-case Qwen/OpenRouter | Narrow scope, but puts tool semantics in the protocol adapter and assumes an origin the evidence does not prove. |
| Explicit shared field parser | **Change B, gated.** Small and reviewable, but it is lenient model input and owes the evidence that class owes. |
| Do nothing beyond A | The honest outcome if the sweep shows no stringified fields. Keep this row; it is a live result, not a strawman. |

## Implementation sequence

**Change A**

1. Close the boundary gap in `max_depth_descends_and_is_bounded_at_both_ends`
   (`fs/list.rs:283`). It tests `0` and `99`, so it does not pin the upper
   edge: `99` fails under `> MAX_DEPTH` and `>= MAX_DEPTH` alike, and nothing
   asserts that `8` *succeeds*. Add `9` (fails) and `8` (succeeds) — this is
   what makes the `>=` mutation below detectable at all, and it is a gap in
   shipped code rather than one introduced by this plan.
2. Add the schema assertion. Confirm it fails against the current
   implementation — `minimum` is `0` and there is no `maximum`.
3. Add the `range` annotation. Confirm the assertion passes and `minimum` is
   `1`.
4. Add the provider-bound schema assertion in the mock harness.
5. Run the gates below. Ship.

**Change B — built as a candidate, shipped on the paired result**

6. Make `score_run` tool-agnostic (`bench.sh:166`) and add the four-state
   per-field breakdown off `tool_started.args`. Land this on its own; it is an
   improvement to the harness independent of B, and bounded as described above.
7. If a local run directory still has its `events.jsonl`, rescore it for
   context. Expect `uncalled` for `list_directory` — the `edit_file` prompt
   forbids it — and treat that as **insufficient evidence**, not a result.
   **Nothing here can drop B.** Skip if no such directory exists.
8. Add the `list_directory` fixture and a prompt that requires descending,
   replacing the read/edit-only instruction at `bench.sh:113` for that
   fixture.
9. **Agree both budgets — pilot and sweep — before the first live call.** The
   pilot is paid too, and its retry loop is unbounded by construction: a
   fixture that does not exercise the field gets fixed and re-piloted, and
   nothing in "one trial" caps how many times that happens. Set its own
   ceiling, separately from the sweep's, and stop at it.
10. **Pilot — one trial, not a result.** Confirm the field comes back `int` or
    `str` rather than `omitted`/`uncalled`. Instrument calibration: its
    numbers are quoted nowhere, and it stays out of `results.tsv` and out of
    any n-count. Re-pilot on a fix, but against the pilot ceiling from step 9
    — it is a separate budget, not an exemption from having one. Exhausting it
    without the field being exercised means the fixture approach is not
    working; stop and reconsider rather than raising the cap in place.
11. Baseline sweep, A only, ten trials, Qwen3.8-Flash alone, at the agreed
    request ceiling. Record `manifest.json`, `results.tsv`, and `verdicts.tsv`
    per the README — per-trial rows, never an aggregate, never `events.jsonl`.
12. Add a synthetic fixture with streamed arguments containing
    `"max_depth":"2"`. Label it synthetic, not a captured Qwen response.
13. Write an execution regression using a temporary nested tree and the raw
    quoted argument. Confirm it fails against the current implementation.
14. Move `lenient_bool` and `unwrap_stringified_json` into `tools/args.rs`;
    confirm the move is behavior-neutral by diff and by the existing
    `fs::edit` tests.
15. Add the optional-integer decoder beside them and opt in `max_depth`. Keep
    range validation where it is.
16. Add the provider-to-tool integration coverage and rejection cases below.
17. Paired sweep, A+B, same fixture, model, ceiling and sampling as step 11.
18. Ship or drop on that comparison. If dropped, the unit tests and the
    harness work still land; only the field opt-in and the decoder come out.
19. Review dependency direction, generated schemas, and errors. Keep the
    in-flight UI polish changes out of this patch's scope.

## Verification

- **Parser cases:** native and string integers, omission, null, zero, leading
  zeros, surrounding whitespace (now accepted), interior whitespace (rejected),
  signs, decimal and exponent forms, Unicode digits, malformed containers, and
  values beyond `usize`. Assert absence differs from failure — that is the
  `#[serde(default)]` trap above, and it is the one case where a passing test
  is load-bearing rather than decorative.
- **Real tool execution:** depth-2 and depth-3 trees, asserting actual returned
  descendants and counts. Depth 1 excludes deeper entries; depth 8 is accepted.
  Compare native against string results without supplying the normalized
  integer to the tool under test — per the repo rule against `f(g())` where the
  defect is that `f` ignores `g`.
- **Schema:** the generated and provider-bound `max_depth` schema accepts
  integers 1–8 and null, and rejects out-of-range integers and strings. The
  parser's compatibility is intentionally wider than the advertised contract.
- **Mock-model integration, cost-free:** `pluto-cli/tests/mock_llm.rs` already
  streams a `list_directory` call with fragmented arguments and asserts
  `args["max_depth"] == 2` at line 202. **Add** a quoted-argument case rather
  than mutating that fixture — mutating it trades the integer-survives-assembly
  assertion for the string one, and both are wanted. Fragment at least one
  quoted argument across SSE chunks.

  Note that `mock_llm.rs` asserts assembled *engine events*, not tool
  execution. The claim "the directory listing succeeds with no argument-error
  retry" needs `pluto-cli/tests/mock_headless.rs`. Inspect the outgoing tools
  schema in the same harness.
- **Mutation checks.** Per the repo rule, at least one mutation drawn from the
  code rather than from the list of known defects:
  - Remove the field opt-in; the original regression must fail. *(known defect)*
  - `> MAX_DEPTH` → `>= MAX_DEPTH`; the upper-bound test must fail. *(known)*
  - `range(min = 1)` alone, dropping `max`; the schema test must fail. *(known)*
  - Drop `#[serde(default)]` while keeping `deserialize_with`; the omission
    test must fail. *(drawn from the annotation, and the defect most likely to
    ship unnoticed, since every explicit-value test still passes)*
  - Change the trim to a leading-only trim; the trailing-whitespace case must
    fail.

  Restore all before final gates.
- **Gates:** focused engine tests, then `cargo test --workspace` — not
  `-p pluto-engine`, per the feature-unification rule — then
  `cargo fmt --check`. If `mock_headless.rs` changes, run its scoped gate and
  the CLI all-target/Clippy checks. Neither change adds UI state or renderer
  work, so no terminal or profiling workload is needed.

## Completion

**Change A is complete when** `max_depth`'s advertised schema states `1..=8`,
the provider-bound request carries it, and no runtime behavior changed.

**Change B is complete when** it reaches any of three ends:

- **Deferred unevaluated** — "not pursued at this cost," recorded as a
  spending decision against the budget above. No technical claim is made and
  none should be read in.
- **Dropped on evidence** — a paired sweep that exercised the field and did not
  beat the A baseline, recorded as "not reproduced in this sample" with the
  trial count, model and request ceiling, never as "the report was wrong."
- **Shipped** — quoted depths succeed with the same traversal as native
  integers
while invalid inputs still fail before traversal, provider arguments remain
intact byte-for-byte, the schema still advertises integers only, leniency lives
in one module, and no model-specific branch or global argument coercion was
introduced.

Mark this plan complete and move it to `docs/plans/done/` when both are
settled — including the case where B is settled by being dropped, which needs
a `## Status` block saying so and pointing at the sweep.
