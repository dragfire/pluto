# Live model discovery and refresh

## Status

Shipped.

## Delivered

- Added provider-specific discovery adapters for OpenRouter, OpenCode, LM Studio,
  and configured OpenAI-compatible endpoints. Provider APIs establish
  availability; models.dev only enriches exact provider/model matches.
- Added normalized discovery results, capability evidence, metadata precedence,
  per-provider cache freshness, legacy cache reads, atomic locked merges, and
  safe handling of partial or incomplete enumerations.
- Added the shared refresh service used by startup, the picker, provider setup,
  and `pluto models sync`, including bounded concurrency, deadlines,
  retry-cooldown behavior, request deduplication, generation checks, and
  per-provider outcomes.
- Published prepared catalog generations into the running registry, resolver,
  command completions, and picker without changing the active runtime model or
  onboarding state.
- Added picker loading/freshness status, provider filters, Ctrl+R refresh,
  empty-provider reachability, selection preservation, capability gating, and
  unavailable-default messaging.
- Kept scripted `--mock` sessions out of live catalog discovery, including
  startup and picker refresh actions against placeholder endpoints.

## Verification

Verification completed:

- `cargo test --workspace --quiet`: passed, including 678 CLI unit tests, 540
  engine library tests with 2 ignored, 5 refresh terminal tests, 17 interrupt
  terminal tests, 4 resize terminal tests, and all other workspace targets.
- `PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants`: passed.
- `cargo check -p pluto-cli --all-targets --features bench`: passed.
- `cargo clippy -p pluto-cli --all-targets --features bench -- -D warnings`:
  passed.
- `cargo test -p pluto-tui --all-features --all-targets`, TUI check, and TUI
  clippy: passed; the application-coupling boundary scan was clean.
- The 23-case `ui::bench` profiling workload passed, including large-picker
  refresh replacement.
- `cargo fmt --check` and `git diff --check`: passed.

The refresh terminal tests cover stored credentials, partial sync persistence,
second-process cache reads, Ctrl+R followed by Escape, same-session model use,
concurrent cache writers, publication after a multi-step turn, and the scripted
mock endpoint guard. The final CLI package run passed 678 tests. Mutation
checks verified provider timestamp comparisons, successful-slice commits,
active binding preservation, and live catalog publication.
