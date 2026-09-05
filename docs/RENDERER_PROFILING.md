# Renderer profiling

Pluto uses four complementary profiling layers. No single number is treated as
the renderer's performance:

```text
fixture comparison  correctness + terminal work over the exhaustive matrix
Criterion           statistically sampled native wall-clock time
iai-callgrind       deterministic instructions, branches, and cache behavior
DHAT                 heap allocations, allocated bytes, and peak live heap
```

The benchmark workload definitions live in `pluto-cli/src/ui/bench.rs`.
Benchmark programs consume that shared code; they do not carry copies of the
renderer.

## What is measured

Five workloads represent different renderer pressure:

| Workload | What it stresses |
|---|---|
| `keystroke` | Input hot path with stable live content |
| `markdown` | Markdown parsing, wrapping, styling, and streaming content |
| `tool` | Completed tool summary and large output |
| `overflow` | Live content exceeding terminal height and cement transition |
| `resize` | Reflow of a long paragraph |
| `approval` | Focused approval list navigation with the composer hidden |

Criterion end-to-end cases cover both renderers, both layouts, and four
representative terminal geometries:

| Geometry | Purpose |
|---|---|
| `20×8` | Tiny terminal and overflow behavior |
| `40×24` | Narrow terminal with wrapping pressure |
| `120×40` | Normal development terminal |
| `240×40` | Wide terminal and long-row encoding |

The end-to-end interval includes normalization, frame creation/emission
planning, terminal command generation, encoding, and an in-memory terminal.
Fixture loading and construction of the input `RenderCase` are outside the
timed interval.

Criterion also measures `normalize`, `compile`, and `plan` separately at
`120×40` in Transcript layout. These isolate where a regression originates;
they must not be added together and compared with the end-to-end result because
the end-to-end pipelines have different orchestration and terminal work.
`compile` starts from an already-normalized `view::Frame`; it measures only
representation conversion, not layout.

The CLI profiler does not replay the JSONL fixtures in `pluto-cli/fixtures/` —
those drive `--mock-playback` for visual review only. It builds its workloads
programmatically against the production registry, so the numbers cannot drift
when a fixture is edited.

The report labels backend calls as `ops`. This is useful within one renderer
across revisions, but it is not a cross-renderer work ratio: legacy can batch a
whole body into one `Write(String)`, while the structured backend sends one
`RenderLine` and one semantic newline command at a time. Compare latency,
payload bytes, written rows, allocations, and instruction counts across
renderers.

## Wall-clock benchmarks with Criterion

Run the optimized benchmark:

```bash
cargo bench -p pluto-cli --features bench --bench renderers
```

Run one group or workload:

```bash
cargo bench -p pluto-cli --features bench --bench renderers -- 'renderer/stages'
cargo bench -p pluto-cli --features bench --bench renderers -- 'markdown'
```

Save and compare baselines:

```bash
cargo bench -p pluto-cli --features bench --bench renderers -- --save-baseline before
cargo bench -p pluto-cli --features bench --bench renderers -- --baseline before
```

Criterion warms each group for two seconds, takes at least 40 end-to-end or 60
stage samples, measures for five seconds, and uses a 3% noise threshold.
Reports are written below `pluto-cli/target/criterion/`.

Interpret the output in this order:

1. Check the confidence interval, not only the point estimate.
2. Treat changes inside the 3% noise threshold as inconclusive.
3. Check whether the change repeats on a quiet machine.
4. Compare the matching workload, layout, and geometry.
5. Use stage benchmarks to locate the change.
6. Check terminal bytes/rows and allocation metrics before concluding that
   lower CPU time means a better interactive experience.

Do not run serious comparisons in debug mode, on battery-saving mode, during
large builds, or while the machine is thermally throttled. Use the same
toolchain, target, feature set, and host for both baselines.

## Deterministic CPU and cache metrics

`iai-callgrind` measures instructions and simulated cache/branch events. It is
more stable than wall-clock timing in CI but requires Valgrind and therefore a
supported Linux environment.

```bash
cargo bench -p pluto-cli --features bench --bench instructions
```

The suite compares legacy and new end-to-end rendering for the keystroke and
markdown workloads at `120×40`. Setup functions construct each `RenderCase`
outside the measured Callgrind region.

Interpretation:

- `Instructions` is the primary deterministic CPU-work signal.
- Cache misses explain cases where instruction counts stay flat but native time
  worsens.
- Branch mispredictions matter only when the absolute count and wall-clock
  result both move materially.
- Callgrind time is not real elapsed time and must not be reported as latency.
- Use generated output under `pluto-cli/target/iai/` with `callgrind_annotate` or
  KCachegrind when function-level attribution is needed.

macOS developers should run this target in a Linux VM/container or CI runner.
Use Instruments Time Profiler locally for native macOS call stacks.

## Heap allocations with DHAT

Run:

```bash
cargo bench -p pluto-cli --features bench --bench allocations
```

The DHAT allocator is active only in this benchmark executable. Workload setup
occurs before profiling begins, so the printed totals cover renderer execution,
not fixture construction. Each workload/pipeline pair gets an independent
profiler.

Metrics:

| Metric | Meaning |
|---|---|
| `allocations` | Total heap allocation count |
| `bytes` | Total bytes allocated over the run |
| `peak-blocks` | Live allocation count at peak heap size |
| `peak-bytes` | Maximum simultaneously live heap bytes |
| `live-blocks/live-bytes` | Allocations still live when rendering returns |

Fewer total bytes does not imply a lower peak, and a lower peak does not imply
fewer allocator calls. Optimize the metric tied to the diagnosed problem.
Non-zero live allocations are not automatically leaks, but a new persistent
increase requires investigation.

DHAT deliberately slows allocation. Compare counts and bytes, not its elapsed
runtime.

## Exhaustive renderer comparison

Run in release mode:

```bash
cargo run --release -p pluto-cli -- --profile-renderers
```

`--profile-resize` is an alias for the same entry point. This mode exits before
database, provider, tracing, and raw-terminal startup, then runs two
source-backed workloads through the production registry: a resize and a theme
switch, each over a large cemented history. It prints layout duration, rows
formatted and replayed, payload bytes, purges, and rebuild counts for each.

Debug builds print a warning first: their timings are diagnostic only. Compare
runs against each other, not against an absolute budget.

## CI policy

Recommended gates:

```text
Every PR:
  cargo test -p pluto-cli
  cargo clippy -p pluto-cli --all-targets -- -D warnings
  cargo bench -p pluto-cli --features bench --no-run

Dedicated stable Linux performance runner:
  Criterion baseline comparison
  iai-callgrind comparison
  exhaustive --profile-renderers comparison

Manual/local investigation:
  DHAT allocation suite
  Instruments/perf/flamegraphs
```

Do not enforce wall-clock thresholds on shared CI runners. Store Criterion and
iai-callgrind artifacts and compare on a pinned, idle runner. A practical review
policy is:

- investigate repeatable wall-clock changes above 5%;
- block repeatable regressions above 10% in a representative workload unless
  the trade-off is documented;
- investigate instruction or allocation increases above 5%;
- always block terminal-state divergence or lost transcript content.

Thresholds are review policy, not correctness facts. Recalibrate them from
observed runner noise rather than weakening a gate after it fails.

## Reading results together

```text
Wall time slower + instructions higher
  likely additional CPU work; inspect stage and Callgrind attribution

Wall time slower + instructions flat + cache misses higher
  likely locality/data-layout regression

Wall time slower + allocations higher
  inspect cloning, formatting, wrapping, and frame buffer reuse

Wall time faster + terminal bytes/rows much higher
  may still feel worse on a real terminal; validate through a PTY

Metrics improve + terminal states diverge
  invalid result; correctness wins
```

Use `cargo flamegraph`/`perf` on Linux or Instruments on macOS only after these
benchmarks identify a repeatable regression. Sampling profilers explain where
time goes; they are less suitable for deciding whether a small change is real.
