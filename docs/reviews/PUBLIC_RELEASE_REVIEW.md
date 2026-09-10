# Public release readiness review: engine, CLI, and TUI

## Status and scope

Reviewed on 2026-09-06 at commit `2c41103c8886a58d0bb5bafe6bd0925de121eb50`.
Line references describe that commit. Use the named symbols to relocate them
after subsequent changes.

Findings were open as written; each one now carries a **Status** line naming
the commit that closed it and the evidence that it stays closed. A finding is
marked fixed only when a test drives the boundary the defect crosses and that
test was observed to fail against the defect.

**Remediation pass, 2026-09-07** — 22 of 24 findings addressed, in order:

| Finding | Commit | Finding | Commit |
| --- | --- | --- | --- |
| R01 | `4ec1eb9` | R13 | `adec3d5` + `ae13842` |
| R02 | `caa20c8` | R14 | `233ee7f` |
| R03 | `fbbd273` | R15 | `4aeaf30` |
| R04 | `af45406` (macOS) | R16 | `f93aeca` + `ae13842`, `69d65a7` |
| R05 | deferred | R17 | `baadab9` |
| R06 | `c720099` + `ae13842` | R18 | `c5a388a` |
| R07 | `2c6db42` | R19 | `c48f88d` |
| R08 | `8dc4b5d` + `ae13842` | R20 | `e6afa91` |
| R09 | `374089a` | R21 | `8a016eb` + `ae13842` |
| R10 | `e0e1dc3` (partial) | R22 | `8e5144a` |
| R11 | `f0e6ddb` + `ae13842` | R23 | `33b1eee` |
| R12 | `0ced2bc` | R24 | `086a9a3` |

**Second pass, 2026-09-09.** The count above was written by the remediation
pass about its own work. A review of that pass — `REMEDIATION_REVIEW.md` —
found six of the commits it credits closed less than the finding required, and
that "22 of 24 fixed" was not supportable as written. The six rows carrying a
second commit are those. In each case the original commit did what its own
Status paragraph describes; what it did not do is reach the boundary the
finding named. Their Status entries below say which part was left.

`ae13842` closes all six, with a follow-up in `69d65a7`, each mutation-verified
against the test that guards it. Every finding above is now either fixed or
one of the two recorded as open — but that sentence is this pass's claim about
its own work, exactly as the count above was, and it carries the same weight
until someone else checks it.

Two are not closed and say so in place: **R05** (Linux bubblewrap isolation)
was deferred rather than written blind, because its own bar is a working
Linux containment test and no Linux machine was available; **R10**'s two
smaller items are done but the check/use race itself remains, which needs
`openat`-anchored operations or OS confinement for the filesystem tools.

Adding Unicode to the repaint sweep for R21 found a defect none of the 24
described: width measured per character let a frame row reach the terminal's
final column. It is fixed with the rest and recorded under R21.

Scope: `pluto-engine`, `pluto-cli`, and `pluto-tui`, plus their shared build,
CI, installation, and release configuration. `pluto-acp`, `repomap`, and
`xtask` were inspected only where they affect those boundaries. This is a
source review with selected adversarial probes, not an exhaustive security
audit, a complete Git-history secret scan, or certification of every platform.

**Verdict as written: this is a substantial development project, but I would
not describe this snapshot as production grade.** The release blockers are
concrete trust, credential, terminal-output, and cancellation defects. More
abstraction or more passing snapshots will not resolve them. Public
development can be appropriate, but address the security findings before
recommending ordinary users run it against sensitive workspaces.

*After the remediation pass:* every P1 in that sentence is closed except the
Linux half of the sandbox story (R05) and the filesystem check/use race (R10).
Neither is a macOS regression — R05 was never verified in the first place, and
R10 is unchanged rather than worsened — but both are unfinished, and a fresh
review, not this one's own report, is what should decide whether the verdict
has moved.

There are useful foundations to preserve: provider-neutral agent events,
typed provider classification and per-provider construction failures, a pure
FSM, a reducer/effects split, a separate terminal backend, SQLite migrations,
atomic filesystem replacement, bounded shell-output collection, and real
HTTP/tmux tests. Evidence includes `agent/fsm.rs`, `providers/mod.rs`,
`tools/fs/mod.rs`, `store/sqlite.rs`, CLI `ui/state.rs`, and TUI `backend.rs`.
These reduce coupling and make failures testable. The findings concern gaps
in their actual contracts, not a recommendation to replace the architecture.

Priority meanings:

| Priority | Meaning |
| --- | --- |
| P1 | Address before claiming safe, reliable production use; security boundary failure, damaging cancellation behavior, or broken advertised installation contract. |
| P2 | Material correctness, reliability, privacy, or verification gap. |
| P3 | Public API or edge-case correctness debt; smaller immediate impact. |

Evidence labels distinguish **reproduced**, **source-confirmed**, and
**platform risk**. Source-confirmed means the implementation establishes the
problem, but a full failing integration test was not run. Platform risk means
the missing protection is visible but exploitability needs platform testing.

## Verification performed

| Check | Result |
| --- | --- |
| `cargo fmt --check` | Passed. |
| `cargo test --workspace --locked` | Passed on macOS ARM64, Rust 1.96.0. Includes CLI integration suites, mock HTTP tests, and tmux suites; tmux was available. Two live web-search diagnostics are intentionally ignored. |
| `cargo clippy --workspace --all-targets --locked --features pluto-cli/bench -- -D warnings` | Passed, including compilation of CLI benchmark targets. |
| `cargo test -p pluto-tui --all-features --all-targets --locked --quiet` | Passed: 90 library tests and one independent `todo` example test. |
| `PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants --locked --quiet` | Passed. |
| TUI application-boundary search required by `pluto-tui/AGENTS.md` | No matches for `Screen`, `CommandRegistry`, or `cement_live_separator`. |
| Targeted probes against the compiled, unchanged workspace libraries | Confirmed findings identified below. Only synthetic credentials and isolated temporary files were used. |
| Working-tree scan for selected common credential/private-key patterns and tracked secret-file extensions | No matching live-secret patterns found. This is deliberately a narrow check, not proof that the repository or history is secret-free. |

The first standalone Seatbelt probe failed to start under the outer execution
sandbox: `sandbox-exec: sandbox_apply: Operation not permitted`. Its control
write also failed, so that attempt proved nothing about confinement. Repeating
it outside the outer sandbox succeeded and produced the R04 results. The final
probe put its fake home outside `/private/tmp`, ensuring the cache write
allowance, rather than the general temporary-directory allowance, was tested.

Not run *for the original review*: Linux bubblewrap integration, a build on
the advertised Rust 1.85,
release cross-compilation/packaging, dependency advisory/license auditing,
live paid-provider tests, and performance benchmarks. The installed compiler
was 1.96.0; Linux was unavailable. No independent `cargo check` invocations
were run: workspace Clippy compiled all targets with the benchmark feature,
and the TUI all-target test compiled its independent application. No profiler
changes were needed because no runtime behavior was edited. Do not mistake
these omissions for passes.

The existing instructions say the theme role-list test fails in a workspace
build. It passed in this review. That historical failure must not be reported
as a current defect without new evidence.

The remediation pass ran `cargo xtask full` (which now includes the workspace
build and the ACP suite), the 1024-case repaint sweep, the tmux suites, and
`cargo +1.94.0 test --workspace --locked` on the newly declared minimum. It
did not run anything on Linux, did not package a release, and did not audit
dependencies — the same omissions as above, and for the same reasons.

## Findings

### R01 — P1 — Credential parse errors print the credential into logs

**Evidence: reproduced.** `pluto-engine/src/credentials.rs:124-139`,
`credentials::load`, logs `%error` when TOML decoding fails. The pinned
`toml-1.1.2+spec-1.1.0/src/de/error.rs:116-142` formatter includes the source
line. The comment claiming the body is omitted is incorrect.

Input and observed warning excerpt:

```text
[providers]
openrouter = "REVIEW_SENTINEL_SECRET" trailing

WARN ... stored credentials are unreadable ...
2 | openrouter = "REVIEW_SENTINEL_SECRET" trailing
```

**Why this is an issue:** a routine syntax mistake copies a protected key into
diagnostic output, which is more likely to be shared and has different access
permissions. `SecretString`'s redacted `Debug` does not protect parser errors.
Inline keys in configuration have the related exposure through
`ConfigError::Parse` (`config.rs:24-29`) and CLI error-chain formatting.

**Fix:** retain structured error category and location without retaining or
formatting secret-bearing input. Audit both `Display` and source chains; merely
removing the source excerpt is insufficient if a deserialization error embeds
the offending value in its message. Correct the misleading comment.

**Acceptance:** capture actual startup/credential-load diagnostics for malformed
files and wrong value types containing a unique fake secret. Assert the secret
is absent from every log, stderr message, `Debug`, and error-chain rendering.

**Status: fixed (4ec1eb9).** `pluto-engine/src/toml_diagnostic.rs` replaces the parser's
error with a category (syntax/shape) plus a 1-based line and column, and
nothing from the document. `credentials::load`, `EngineConfig::load`,
`CliConfig::load`, and `parse_config_doc` all decode in two steps and report
through it. Guards: `credentials::tests::a_malformed_file_does_not_log_the_credential`
and `a_wrongly_typed_value_does_not_log_the_credential` capture the real
`tracing` output of `load`; `config::tests::a_malformed_config_keeps_an_inline_key_out_of_the_error`
and `a_wrongly_typed_config_value_stays_out_of_the_error` walk the whole error
chain. All four fail with the original rendering restored;
`toml_diagnostic::tests::a_position_counts_characters_from_the_enclosing_line`
fails under an `rfind`→`find` mutation of the position helper.

The parser's `message()` is not retained even with the source excerpt removed:
`serde` quotes the rejected value in its own message, which the shape tests
cover. The cost is that the diagnostic no longer says *what* was expected;
the position is what locates the mistake.

### R02 — P1 — Provider credentials and shell exclusions can disagree

**Evidence: reproduced exclusion mismatch; reload defect source-confirmed.**
`providers/mod.rs:398-405` authenticates built-in providers with a configured
`api_key_env`, but `credential_environment` at `:462-476` excludes their default
variable names. For `[providers.openrouter] api_key_env = "REVIEW_CUSTOM_TOKEN"`,
the probe returned only `["OPENROUTER_API_KEY"]`. `tools/bash.rs:243-245`
inherits the environment and removes only the returned names.

There is a second route: `runtime.rs:418-432` computes exclusions at startup,
while `runtime::reload_providers` at `:593-610`, CLI
`runtime/reload.rs:128-130`, and `AgentRunner::reload_providers` at
`agent/runner.rs:496` replace the registry/resolver without refreshing the
execution policy. A provider added during a session can begin using an
inherited credential variable that the old policy does not hide.

**Why this is an issue:** shell tools can recover a key currently used by the
engine. The bug crosses two modules that independently decide what a
credential is; filesystem sandboxing does not remove environment variables.

**Fix:** resolve credential provenance once into a typed provider configuration
and derive exclusions from that result, including overrides. Publish provider
and credential-policy updates together. Preserve exclusions for credentials
used by still-running requests; a conservative session-wide union is simpler
than immediately removing old names.

**Acceptance:** launch the real binary with a fake overridden credential, then
request a sandboxed environment read; assert an ordinary control variable is
visible and the secret is absent. Repeat after adding/reloading a provider
without restarting. Cover built-in, custom, and web-search credentials.

**Status: fixed (caa20c8).** `providers::credential_environment` now contributes both a
built-in kind's default variable and any `api_key_env` override its section
declares, sorted and deduplicated. `runtime::credential_environment` is the
single derivation over providers *and* web search, used by `build` and by
`reload_providers`; `ProviderReload` carries the result and
`AgentRunner::reload_providers` applies it to the live policy before swapping
the registry. `ExecutionPolicy`'s exclusion set is shared like `approval` and
grows by union only, so a credential is never un-hidden while a request that
uses it is still streaming.

Guards run real child processes, not the policy accessor:
`tools::bash::tests::an_overridden_provider_credential_is_removed_from_a_real_command`
derives the list from a config through the production path, and
`agent::runner::tests::reloading_providers_hides_the_new_credential_from_the_next_command`
spawns a command before and after a reload. Both fail with their defect
restored; the union half fails under an extend→replace mutation of
`ExecutionPolicy::exclude_environment`.

Not covered by an end-to-end binary run: `pluto run` builds its provider from
`--base-url`/`--api-key-env` and never reads `[providers]`, so the
config-driven override has no headless entry point to drive. The tests above
cross the process boundary that the defect is observable at (a spawned shell),
but the acceptance's "launch the real binary" remains unmet for the reload
case.

### R03 — P1 — Untrusted content can issue terminal control commands

**Evidence: reproduced encoding path.** CLI `ui/toolview.rs:815-823` wraps
opaque tool output and constructs styled spans without sanitizing controls.
TUI `text.rs:255-270` retains control characters and `render.rs:304-340`
emits the contents of `Plain` and `Styled` spans verbatim. `backend.rs:126-128`
writes the encoded bytes. The probe passed `safe\x1b[2J\x1b[HFORGED` through
`wrap_text` and styled encoding; both screen-control sequences survived.

**Why this is an issue:** a file, subprocess, provider response, or displayed
command can alter the terminal outside the renderer's model. It can erase or
forge visible transcript/approval text. Other terminal features, including
clipboard operations, depend on terminal configuration and were not tested.
This is also a geometry bug: treating escape bytes as text does not make the
terminal treat them as text. Styled spans are not a sanitization boundary.

**Fix:** define a safe text type or sanitize untrusted text before layout so
width calculation and emission use the same representation. Escape or remove
C0/C1 controls, CSI/OSC/DCS sequences and embedded row/cursor movement.
Normalize tabs/newlines according to each layout contract. Keep raw control
emission an explicit trusted-backend operation; if tool SGR colors are needed,
parse an allowlisted subset into semantic styles.

**Acceptance:** drive actual tool-result and approval rendering through the
backend and an independent terminal oracle, using control-bearing output and
filenames. Assert no unrequested cursor movement, screen erasure, or OSC
sequence reaches the terminal. Include controls split across stream chunks.

**Status: fixed (fbbd273).** `pluto-tui/src/sanitize.rs` defines two contracts:
`for_layout` runs before wrapping, truncation, and span construction, and
`for_emission` runs in `encode_span`. Both remove C0/C1/DEL and CSI, OSC, DCS
and two-character escape sequences, including truncated ones; the layout
contract keeps `\n` for the wrapper to split on and expands `\t`, which the
wrapper otherwise could not measure. `Span::plain`/`Span::styled` sanitize on
construction, so a style is no longer a sanitization boundary, and `respan`
now routes a cut `RawAnsi` fragment through the constructor rather than
depositing its broken escape bytes into a `Plain` span. `RawAnsi` remains the
one explicit path for raw bytes.

Sanitizing *before* measurement is the part that also fixes the geometry:
`unicode_width` counts an escape sequence's parameters as three printable
columns for `\x1b[2J` while the terminal draws none. Four transcript goldens
changed because a tab in tool output now occupies measured columns instead of
silently overflowing the frame.

Guard: `ui::regression_seeds::hostile_tool_output_cannot_erase_the_screen_or_move_the_cursor`
renders a hostile filename, tool result, and streamed answer through the real
compiler, driver, and backend into `vt100`, and compares the resulting screen
and cursor position against a benign twin with identical visible characters.
It fails with the sanitizer disabled; `sanitize::tests::c0_c1_and_delete_are_removed`
fails under a mutation of `is_control` that drops the C1 range.

A sequence split across two markdown tokens loses its introducer and renders
as literal text rather than disappearing. That is inert but visible, and the
test states it rather than asserting the twin comparison over streamed text.

### R04 — P1 — The sandbox allows modification of credentials and host executables

**Evidence: reproduced on Seatbelt; shared write policy source-confirmed.**
`tools/sandbox.rs:25-34` marks entire `.cargo`, `.rustup`, `.npm`, and other
home directories writable. `seatbelt_profile` at `:328-359` subsequently denies
only `file-read*` for credentials. It does not revoke writes. The fake home
was outside the workspace and outside `/private/tmp`.

```text
sandbox status: exit status: 0
sandbox workspace control: true
credential changed: true
executable changed: true
```

The modified files were fake `~/.cargo/credentials.toml` and
`~/.cargo/bin/review-tool`. The latter is representative of executable paths
under the allowed directories; no real executable was modified.

**Why this is an issue:** denying reads does not prevent credential destruction
or replacement. Writable toolchain executables also allow a sandboxed command
to plant code later executed by an ordinary host command. Those directories
are not merely disposable dependency caches. Bubblewrap's writable binds
include the same broad directories, although its credential-file masking has
different write semantics and was not executed here.

**Fix:** deny both reads and writes to credential locations on macOS. Keep
installed executables/toolchains read-only and grant only explicitly necessary
cache subdirectories. Prefer session-owned caches. Treat host toolchain
installation/update as a separately authorized operation. Review sockets and
other writable shared resources as well as ordinary files.

**Acceptance:** real-platform tests must allow a workspace build/cache write
while refusing credential overwrite, unlink, rename, and executable replacement.
Place denied controls outside all generally writable temporary roots. Test
both absent and existing credential files and parents.

**Status: fixed for macOS (af45406); Linux follows R05.** `WRITABLE_HOME_CACHES` now
names cache subdirectories (`.cargo/registry`, `.npm/_cacache`,
`.gradle/caches`, `.m2/repository`, …) instead of whole tool homes, which is
what removes the write from both backends: Seatbelt denies by default and
bubblewrap binds read-only. `.rustup` is gone entirely — installing a
toolchain would need `.rustup/toolchains`, which is now read-only, and that is
a host operation to approve. `DENIED_HOME_PATHS` gains `.m2/settings.xml` and
`.gradle/gradle.properties`, and a new `READ_ONLY_HOME_PATHS` names installed
executables and the configuration that steers execution (`.cargo/bin`,
`.cargo/config.toml`, `.rustup/toolchains`, `.local/bin`, `.gradle/init.d`).
A final `(deny file-write*)` block covers both lists plus `~/.pluto`.

Guard: `tools::bash::tests::a_seatbelt_backed_call_cannot_damage_credentials_or_plant_an_executable`
drives the real tool and kernel with a fake home under `/var/folders` —
outside `/private/tmp` and `/private/var/tmp`, the writable temporary roots —
and attempts overwrite, unlink, rename, executable replacement, config
append, and creation of a credential file whose parent does not exist, with a
workspace write and a cache write as controls. It fails when
`WRITABLE_HOME_CACHES` is restored to `.cargo`.

The explicit `(deny file-write*)` block is defence in depth today: the
narrowing already leaves those paths unwritable, so the platform test passes
with the block removed. Its guard is
`tools::sandbox::tests::credentials_and_installed_executables_are_denied_writes`,
which is a profile assertion, not a kernel one — stated so the next reader
does not mistake it for platform evidence. Writable sockets and other shared
resources under `(allow network*)` were not reviewed.

### R05 — P1 — Linux sandbox isolation needs a platform security gate

**Evidence: platform risk, not a reproduced Linux escape.**
`tools/sandbox.rs:369-419`, `bubblewrap_args`, binds the host root read-only,
mounts `/proc`, shares the network, and selectively masks paths. It does not
request PID isolation, a new session, or syscall filtering. The CLI does not
close normal shell stdin (`tools/bash.rs:238-249`).

**Why this is an issue:** a read-only filesystem view does not isolate processes,
terminal access, or host service sockets. The bubblewrap maintainers explicitly
require the caller to design the policy and call out terminal injection and
exposed D-Bus sockets as hazards. See the
[upstream security limitations](https://github.com/containers/bubblewrap/blob/main/README.md#limitations).
Which escapes are available depends on kernel settings, socket availability,
and process permissions; this review does not claim they all work on every
Linux installation.

**Fix:** design a Linux-specific policy for process visibility, terminal access,
inherited descriptors, and IPC sockets. Evaluate `--unshare-pid`,
`--new-session`, a reduced mount view, closed stdin, and appropriate syscall
restrictions against the real shell-process cleanup contract. Keep intentional
network access explicit. Require a working Linux containment test before
advertising equivalent protection to macOS.

**Acceptance:** on Linux, test allowed workspace work alongside attempted host
process/terminal access, credential access through alternate filesystem views,
and exposed host-service sockets. Exercise cancellation and descendants under
the selected namespace layout. A successful `true` probe is not this test.

**Status: open, deliberately deferred.** Held back rather than written blind:
the finding's own bar is a working Linux containment test, and no Linux
machine is available to this work. Writing `--unshare-pid`, `--new-session`
and a reduced mount view without executing them would produce exactly the
unverified protection claim this finding is about. R04's narrowing of
`WRITABLE_HOME_CACHES` does reach bubblewrap — its writable binds come from
the same list — but that is a filesystem change, not the process, terminal,
and IPC isolation this finding asks for.

### R06 — P1 — First launch promotes repository configuration to global trust

**Evidence: source-confirmed.** CLI `paths.rs:65-81`,
`migrate_workspace_config`, copies a working-directory `pluto.toml` into
`~/.pluto/config.toml` whenever the destination is absent. Bootstrap calls it
before loading configuration (`runtime/bootstrap.rs:55-61`); ACP and headless
startup also call it. No provenance or explicit migration choice is required.

**Why this is an issue:** a newly cloned repository can install global provider
endpoints, `tools.approval = "auto_approve"`, sandbox settings, or an external
runner. Starting Pluto in that repository establishes authority for future
sessions elsewhere. A legacy-config convenience crosses the boundary between
repository-controlled content and user-controlled execution policy.

**Fix:** make legacy import an explicit migration command or require a concrete
review of sensitive settings before import. First-run defaults should come
from the binary. If project configuration is supported, model trust and scope
explicitly and prohibit untrusted project settings from relaxing host policy.

**Acceptance:** launch each frontend with an isolated fresh home inside a
repository containing a hostile synthetic `pluto.toml`. Assert it neither
persists those global settings nor activates approval/sandbox changes. Test
the authorized migration path separately.

**Status: fixed (c720099), completed in ae13842.** Removing the automatic
import was right and stands. What it left was an upgrade path no user could
walk: startup writes the default global config and *then* prints "run `pluto
config migrate`", and migration refused whenever a global config existed — so
the launch that advertised the command was the launch that closed it.
`ae13842` gates the refusal on the config being byte-for-byte the default
template rather than merely present. See F03 in `REMEDIATION_REVIEW.md`.

`migrate_workspace_config` is replaced by
`legacy_workspace_config` (reports) and `import_workspace_config` (copies,
refusing to overwrite). All three frontends now warn and continue instead of
importing; first-run defaults come from the binary. The authorized path is
`pluto config migrate`, which prints what the file would grant — approval,
sandbox, sandbox runner, provider endpoints and whether one carries an inline
key, custom agent count — and imports only with `--yes`.

Guard: `mock_headless::a_repository_pluto_toml_does_not_become_global_configuration`
runs the real binary in a workspace holding a hostile `pluto.toml` with an
isolated `HOME`, and asserts the command is denied rather than auto-approved,
that nothing was persisted globally, and that the user was told. It fails when
the import is restored. The harness now also sets the child's working
directory to the test workspace, without which no test could see this file at
all. `runtime::config::tests` cover the review output, including that an
inline key is reported but never printed.

Only the headless frontend is driven end-to-end; the TUI and ACP paths share
`legacy_workspace_config` but have no equivalent test here.

### R07 — P2 — File limits are enforced after unbounded allocations

**Evidence: reproduced.** `tools/fs/read.rs:285` calls `read_until` into a
growing `Vec` before checking `scanned > scan_limit` at `:301`. It also reads a
whole look-ahead line before noticing that the requested window has settled.
`tools/fs/write.rs:147` similarly reads the entire existing file before the
final-size check; a small replacement does not bound its pre-image allocation.

The real `ReadFileTool::execute` read a 64 MiB no-newline file with a 1 KiB
scan limit and 4 KiB output limit. It eventually returned:

```text
start_line 1 lies beyond the first 1024 bytes of the file
maximum resident set size: 77905920 bytes
```

**Why this is an issue:** a generated/minified file can exhaust memory despite
the configured limit. Concurrent reads multiply the allocation, and aborting
the async caller does not stop the blocking read (R08). The error is also
misleading for a request beginning at line 1. The tool's “safe at any size”
description is not supported by the implementation.

**Fix:** bound bytes while reading, including line accumulation and look-ahead,
using fixed buffers or a capped reader. Detect oversized lines without
materializing them. Bound existing-file reads in write/edit paths as well;
metadata checks alone need an actual read cap to handle file growth.

**Acceptance:** use a large single line, a small requested line followed by a
large line, and a growing file. Measure allocation or enforce a process memory
limit while driving the real tools. Assert a classified size/line error and
unchanged files, with resource use proportional to the configured limit.

**Status: fixed (2c6db42).** `read_file` reads each line through `take(scan_limit + 1)`,
so a line is bounded by the limit rather than by the file, and the look-ahead
that proves "there is more" is bounded with it. An over-long line is now its
own classified error instead of the misleading "start_line 1 lies beyond the
first N bytes". `read_within_limit` in `fs/mod.rs` bounds the pre-image reads
in `write_file` and `edit_file`, which a metadata check alone cannot: the file
can grow between the check and the read. The tool description no longer claims
a whole-file read is "safe at any size".

Guard: `pluto-engine/tests/fs_allocation_limits.rs` installs a counting global
allocator — hence its own single-test binary — and drives the real tools
against a 64 MiB single-line file and a one-line window followed by a 32 MiB
line, asserting peak allocation stays under 1 MiB against a 1 KiB limit and
that the refused write left the file unchanged. Against the original
`read_until` it peaks at 67,119,127 bytes.
`read::tests::a_line_ending_exactly_on_the_scan_limit_still_reads` fails under
an off-by-one mutation of the cap.

The growing-file case is covered by construction — the read is capped rather
than trusted to metadata — not by a racing writer.

### R08 — P1 — Cancellation can report completion while filesystem mutations continue

**Evidence: source-confirmed.** `tools/fs/write.rs:91-95` and
`tools/fs/edit/mod.rs` run mutations in `spawn_blocking` workers. There is no
cancellation token or separately supervised worker completion. Meanwhile,
`agent/runner.rs:2740-2760`, `halt_background_work`, aborts and joins the outer
async tool handles. Once started, those blocking closures keep running.
This behavior is explicitly documented in the pinned Tokio 1.52.3 source,
`src/task/blocking.rs:106-120`.

**Why this is an issue:** cancelling a tool can record it as cancelled and
make the composer usable while the worker later renames files and updates
ledgers. A follow-up prompt can race the old operation. Joining an aborted
async wrapper proves nothing about its detached blocking work. This is a
lifecycle/side-effect correctness problem, not just slow cancellation.

**Fix:** give mutations an explicit cancellation and commit lifecycle. Keep
worker handles supervised until they acknowledge cancellation or finish an
already-started commit. Check cancellation before irreversible steps, and
report committed or partially committed outcomes accurately. Do not expose
idle/reusable state before the required filesystem cleanup boundary finishes.

**Acceptance:** force a barrier between staging and rename, cancel through the
actor, and release the barrier. Assert the final file state, persisted outcome,
idle/composer state, and behavior of a follow-up request and second process.
Use deterministic synchronization; a sleep around a tiny write is insufficient.

**Status: fixed (8dc4b5d), completed in ae13842.** The drain below is real, but
`RuntimeSession` still aborted the actor 500 ms into shutdown, and aborting the
future that awaits `TaskTracker::wait()` does not stop the blocking workers it
was waiting on — so shutdown could report complete with a mutation still live.
An actor exiting with an error reached none of the `settle` calls at all.
`ae13842` moves the final drain to the session, after the join/abort pass, and
`settle_within` reports `StillRunning` rather than letting a bounded wait pass
for proof. See F01 in `REMEDIATION_REVIEW.md`.

`MutationSupervisor` on `ExecutionContext` owns the blocking
workers: `spawn` tracks them, `token` is what they check, and `settle` cancels,
waits for every in-flight worker, then reopens with a fresh token so the next
turn is not born cancelled. `write_file` and `edit_file` check the token
immediately before `atomic_persist`/`commit_all` — after that point the commit
runs to completion, because a half-applied rename is worse than a late one —
and the runner calls `settle` after every `halt`: cancellation, shutdown, and
active-time exhaustion.

Guards: `tools::context::tests::settle_waits_for_a_worker_that_has_already_started`
parks a worker on a channel barrier, starts `settle`, and asserts it cannot
return until the worker commits; it fails when the wait is removed.
`tools::fs::tests::a_cancelled_turn_commits_neither_a_write_nor_an_edit` drives
both real tools with a cancelled token and asserts the files are byte-identical;
it fails when the pre-commit checks are removed.
`MutationEnv` bundles what a worker needs, which is also what keeps the
parameter lists readable.

Not covered: the composition — cancelling *through the actor* with a barrier
inside the commit, a follow-up request, and a second process. The two halves
are each tested at their own boundary, but no test drives the FSM end to end
through a cancelled mutation, so the ordering claim rests on the call sites
being right rather than on an observed run.

### R09 — P2 — External-runner input is outside the command timeout and cleanup guard

**Evidence: reproduced.** `tools/bash.rs:250-271` spawns the runner and awaits
`stdin.write_all`/`shutdown` before constructing `ProcessGroupGuard`; the
configured timeout begins at `:309`.

A synthetic runner `/bin/sleep 1`, a 1 MiB request, and a 50 ms command timeout
still had not returned when an outer 250 ms timeout expired.

**Why this is an issue:** a runner that does not consume stdin, or fills its
output pipe before consuming input, can hang before the timeout and concurrent
output draining start. Cancellation in this interval also lacks the process
group guard, so descendants do not have the same cleanup guarantee.

**Fix:** install cleanup ownership immediately after spawn and put request
writing, output draining, waiting, and shutdown under one deadline. Drain
stdout/stderr concurrently with writing the request. Ensure every error path
joins or aborts reader tasks and accounts for descendants.

**Acceptance:** real subprocess tests for a runner that never reads stdin,
one that writes more than a pipe buffer before reading, and one that forks
before blocking. Verify deadline, process death, and subsequent tool reuse.

**Status: fixed (374089a).** `ProcessGroupGuard` is taken immediately after the spawn,
before anything that can block, and the request write moved inside the `run`
future — so it is under the same deadline as the wait and happens after both
output readers are draining. The payload is serialized before the spawn, which
leaves the spawn as the only fallible step between it and the guard. A
non-runner command now gets `Stdio::null()` for stdin rather than inheriting
the terminal the user is typing into.

Guards, both real subprocesses:
`a_runner_that_never_reads_its_request_still_hits_the_timeout` sends a 1 MiB
request to a runner that only sleeps, under an outer timeout far above the
command timeout;
`a_runner_that_writes_before_reading_does_not_deadlock` has the runner emit
1 MiB before reading a 1 MiB request, which blocks in both directions at once.
Both fail with the write restored to its old position.

Not covered: a runner that forks before blocking, and reuse of the tool after
a timeout.

### R10 — P1 — Canonical path checks do not provide a race-resistant file boundary

**Evidence: source-confirmed check/use gap; no adversarial race exploit run.**
`tools/context.rs:533-577` resolves paths into `WorkspacePath`, then tools open
them later by pathname. `tools/fs/mod.rs:94-119` validates a target before
`Staged::commit` at `:149-169` renames by pathname. Revalidation is valuable,
but another filesystem operation can change an ancestor after the check.
`write.rs:120-125` also creates missing parents before revalidation.

**Why this is an issue:** a concurrently replaced ancestor can make an earlier
workspace path resolve elsewhere when it is opened or renamed. In-process
per-path locks do not constrain a subprocess or another Pluto process. These
tools run in the host process, outside the bash sandbox. A canonicalized
`PathBuf` is evidence about one instant, not a lasting filesystem capability.

**Fix:** anchor operations in opened directory/file handles with validated
resolution rules, or execute filesystem tools inside an OS confinement
boundary. Preserve platform-specific protections behind a small filesystem
adapter. Make `ExecutionContext.workspace_root` private and construction
fallible rather than retaining a noncanonical root on canonicalization failure.
Document the remaining concurrent-writer contract; repeated path checks are
not an atomic compare-and-swap protocol.

**Acceptance:** deterministically swap an ancestor between resolution and
open/stage/rename using isolated inside/outside sentinels. Prove outside
contents are neither read nor changed and no outside directories are created.
Include symlinks and independent processes, not only two in-process tool calls.

**Status: partially fixed (e0e1dc3) — the race remains.** Two of the three items are
done: `ExecutionContext::workspace_root` is private behind an accessor, so a
caller cannot build paths by concatenation around the resolvers, and
`ExecutionContext::new` is fallible, so production construction rejects a root
that cannot be canonicalized instead of silently retaining a non-canonical one
that every later check compares against. `with_policy` keeps the lenient
fallback and is now documented as test-only.

The check/use gap itself is **not** closed. `tools/fs/mod.rs` now states what
the checks do and do not guarantee: the per-path lock orders Pluto's own calls
and nothing else, the digest check catches a moved pre-image, and
`revalidate_target` narrows the rename window without closing it. Closing it
needs `openat`-anchored operations or running these tools inside an OS
confinement boundary — they run in the host process, outside the `bash`
sandbox — which is a larger change than this pass. The acceptance test is
therefore not written; writing one that passes against the current design
would be the wrong outcome.

### R11 — P2 — Stream errors and incomplete responses can become successful turns

**Evidence: reproduced parser behavior; completion behavior source-confirmed.**
`providers/openai_types.rs:8-18` defaults the stream envelope and ignores an
unknown `error` field. `OpenAiParser::parse_event` (`openai.rs:148-177`)
therefore parses an upstream error object as no events:

```text
{"error":{"message":"REVIEW_UPSTREAM_FAILURE","code":500}}
=> Ok([])
```

`providers/utils.rs:9-48` ends silently at EOF.
`agent/runner.rs:2363-2403` explicitly converts EOF without `Done` into
`LlmCompleted`. A `[DONE]` marker without a recorded stop reason also defaults
to `EndTurn` (`openai.rs:132-143`). There is no success Content-Type check
before the HTTP body enters the SSE parser (`openai.rs:395-400`).

**Why this is an issue:** a streamed provider error, premature close, or HTTP
200 HTML proxy page can look like an empty or truncated successful answer.
Buffered partial think-tag text and usage may be lost. Users and headless
automation cannot distinguish completion from interruption reliably.

**Fix:** decode error envelopes before ordinary chunks; require a coherent
completion contract. Track provider finish reason separately from transport
EOF, and preserve partial text as interrupted on premature closure. Where an
endpoint legitimately omits `[DONE]`, accept a validated terminal event under
an explicit adapter policy, rather than treating every EOF as success.

**Acceptance:** real HTTP tests for a midstream error, EOF before finish,
finish-without-sentinel compatibility, HTTP 200 HTML, and partial buffered text.
Assert persisted partial content and terminal status, not just parser output.

**Status: fixed (f0e6ddb), completed in ae13842.** The envelope check below was
written to ignore any frame containing `choices`, which is precisely the shape
OpenRouter documents for an error after the response is committed mid-stream —
a top-level `error` beside `choices` with `finish_reason: "error"`. That frame
parsed as an ordinary chunk and `on_eof` then read the recorded finish reason
as proof of success, so a supported provider's documented failure arrived as an
empty or partial successful answer. `ae13842` keys on a non-null `error`
whatever else the frame carries, and fails on `finish_reason: "error"`
independently. See F02 in `REMEDIATION_REVIEW.md`.

Three changes. `stream_error_message` rejects an upstream
`{"error": …}` frame before the chunk shape is applied — narrowly, an object
with `error` and no `choices`, so a vendor extension on a real chunk is still
a real chunk. `SseStreamParser` gains `on_eof`, making "what a closed
connection means" an explicit adapter decision: the OpenAI adapter answers
`Done` when a `finish_reason` was recorded (the endpoints that legitimately
omit `[DONE]`) and a transport error otherwise, so EOF is no longer silently a
completed turn. And an HTTP 200 whose content type is HTML is rejected with a
message naming `base_url`.

Guards are real HTTP through the real provider:
`a_midstream_error_frame_fails_the_turn`,
`a_stream_that_ends_without_finishing_is_not_a_completed_turn`,
`a_finish_reason_without_the_done_sentinel_still_completes` (the compatibility
half), and `an_html_page_is_rejected_rather_than_read_as_an_empty_answer`. The
first two also assert the partial text still arrives, which the runner's error
path persists. All three failing cases pass again with their defect restored.

Content type is a denylist, not an allowlist: local servers are casual about
the header, and `on_eof` already catches anything that produces no events.
Usage accounting on an interrupted stream is unchanged — it rides `Done`.

### R12 — P2 — Provider input does not have enforceable byte limits

**Evidence: source-confirmed.** `providers/openai.rs:373-390` buffers the whole
HTTP error body; `providers/utils.rs:14` delegates SSE buffering without a
frame-size guard; `ToolCallAssembler::push_args` appends indefinitely. The
runner accumulates complete assistant/reasoning strings (`runner.rs:2287-2291`,
`:2415-2432`). Model catalog adapters such as `models/metadata.rs:107-111`
also deserialize whole response bodies. Web search already provides a bounded
response-reading example in `tools/web_search.rs`.

**Why this is an issue:** timeouts and eventual token accounting do not cap
memory. A malfunctioning/custom endpoint can send a huge event, argument
string, error page, or catalog before those controls stop it. Backpressure
limits queued events, not a single event or accumulated response.

**Fix:** define explicit body, SSE-frame, tool-argument, call-count, and total
response limits at the adapter boundary. Apply caps during decoding, including
chunked bodies without Content-Length. Return typed limit errors and retain
bounded partial content where useful.

**Acceptance:** a local HTTP server streams oversized bodies/events and many
small argument fragments. Assert bounded allocation and a classified failure;
do not allocate the whole attack payload in the test client before measuring.

**Status: fixed (0ced2bc).** `providers::limits` states the four caps in one place —
whole response, tool-call arguments, error body, catalog document — with the
reasoning for the numbers. `bounded_bytes` wraps the byte stream *before*
`eventsource` sees it, because that is what buffers until a frame terminator,
so one unterminated frame and the whole response are capped together.
`push_args` became fallible and caps the accumulation rather than the
fragment, since many small fragments reach the same memory as one large one.
`bounded_body` replaces `Response::text` for error bodies, and
`bounded_catalog_json` replaces `Response::json` in all four catalog and
metadata readers.

Guards: `a_stream_with_no_terminator_is_cut_off_at_its_byte_limit` drives
`bounded_bytes` with a small limit and a lazily generated stream — neither
side ever holds the payload, which is the point — and
`tool_call_arguments_are_bounded_across_fragments` pushes 64 KiB at a time
until it is refused. Both fail with their bound removed. A first attempt
served the oversized stream from a real socket; it hung and moved 64 MiB per
run, and the limit under test is the same code either way.

Not bounded: the runner's accumulated assistant and reasoning strings. They
grow under the prompt-turn token budget, which is a different control and a
weaker one; nothing here changes that.

### R13 — P2 — Preference writes can truncate configuration or lose concurrent updates

**Evidence: source-confirmed.** CLI `config.rs:317-319`, `write_config_doc`,
uses `fs::write` on the live config. `state.rs:62-70` does the same for state.
Provider configuration has a separate atomic writer at
`config/provider_section.rs:145-168`, but all of these read/modify/write paths
lack a common cross-process lock. Credentials and preferences also have
independent writers.

**Why this is an issue:** a crash or disk error after truncation can destroy the
file needed for startup. Two sessions can read the same config and overwrite
each other's unrelated changes. Atomic rename alone prevents torn files, not
lost updates. Provider setup already has different durability behavior from
ordinary model/theme selection.

**Fix:** use one config persistence boundary: acquire a stable lock file,
re-read under lock, apply format-preserving changes, write an exclusive sibling
temporary file, sync, rename, and sync the parent when durability is promised.
Use a suitably lighter atomic strategy for disposable MRU state. Preserve
permissions and explicitly handle conflicts with noncooperating editors.

**Acceptance:** inject failures before/after rename and test two independent
processes changing different keys. The original or complete replacement must
remain parseable, unrelated keys/comments must survive, and failure reports
must say whether a change landed.

**Status: fixed (adec3d5), completed in ae13842.** The atomic-rename work below
stands. What it did not cover is that `state.toml` was still written whole from
the session's in-memory value, and that file holds
`last_agent_by_workspace` — so a session that loaded it an hour ago wrote back
an hour-old map, and choosing an agent in one project silently erased another
project's mapping and changed what its next launch opened on. The disposition
justified the missing lock as costing at most MRU ordering; that was the part
that was wrong. Rename cannot merge two snapshots and a lock around writing one
would only serialize them. `ae13842` persists the operation under the lock
instead. See F06 in `REMEDIATION_REVIEW.md`.

`pluto_engine::persist` is the one persistence boundary.
`update` holds a lock on `<path>.lock` across read, edit and rename — reading
*inside* the lock, since a caller that read first would merge into a stale
copy — and `write_atomic` is the rename half alone, with the temporary file
created in the destination directory, its mode set before the contents are
written, `fsync` on the file, and `fsync` on the parent so the new name
survives a power loss as well as the new bytes. Replacement preserves the
existing file's mode, so an atomic write can no longer widen permissions on a
config the user restricted.

`CliConfig::persist_compaction`, `persist_ui*` and `persist_ui_activity_detail`
go through `edit_config_doc`, which is `persist::update` plus the
format-preserving `toml_edit` parse. `provider_section::append` takes the same
lock and re-reads under it, so its duplicate-section check is made against the
file as it is rather than as it was; its private copies of the atomic writer
are gone. `CliState::store` uses `write_atomic` without a lock, documented:
that file is written whole rather than merged, so the cost of a race is one
session's MRU ordering.

Guards: `two_processes_changing_different_keys_do_not_lose_either` spawns real
processes that take the lock, signal that they hold it, and sleep — so the
Rust writer contends with a lock another process holds rather than running
before them — and `concurrent_updates_do_not_lose_each_other` covers the
in-process case. Both fail with the lock removed;
`a_failed_edit_leaves_the_original` and
`a_restricted_file_stays_restricted_across_an_update` cover the other two
claims.

Not done: injecting a failure between rename and parent fsync. The
`AppliedNotDurable` distinction that `tools/fs` makes for file mutations has
no equivalent here — a failed config write reports failure without saying
whether the rename landed.

### R14 — P2 — Adding a credential can overwrite a damaged credential store

**Evidence: source-confirmed.** `credentials::load` (`credentials.rs:105-141`)
returns an empty `Credentials` value for unreadable or malformed content. CLI
provider setup (`runtime/providers.rs:207-212`) uses that same forgiving read,
adds one key, and replaces the store.

**Why this is an issue:** graceful degradation for session startup becomes data
loss during a write. A damaged file containing recoverable keys is replaced
with a one-provider file, and the caller cannot distinguish “absent” from
“failed to read.” Two simultaneous provider additions can also lose keys
without the lock described in R13.

**Fix:** separate tolerant read-only startup from strict read-modify-write
loading. Credential mutation should return a typed read/parse error and leave
the original bytes untouched. Allow replacement/recovery only as an explicit
operation. Add durable writes and a common lock for credential mutations.

**Acceptance:** drive provider addition against malformed and unreadable
credential files containing fake existing keys. After failure, assert exact
original bytes. Test concurrent additions preserving both credentials.

**Status: fixed (233ee7f).** `load` keeps its tolerance, which is right for starting a
session; `load_strict` returns a typed `CredentialReadError` distinguishing
"absent" from "could not be read", and `update` takes the `persist` lock,
strict-reads under it, applies the edit, and writes. Provider setup uses
`update`, so a damaged store is now a refusal rather than a replacement, and
two concurrent additions queue instead of each writing back the one key it
added. `store` goes through `persist::write_atomic`, which adds the parent
fsync and keeps the owner-only mode set before the secret is written.

Guards: `adding_a_credential_to_a_damaged_store_fails_and_changes_nothing`
asserts the exact original bytes survive and that the error does not quote
them (R01's contract), `an_unreadable_store_is_an_error_rather_than_an_empty_one`
covers the permissions case, and `an_update_keeps_the_keys_it_did_not_touch`
is the control. The first fails when `update` reads tolerantly again.

Concurrency is covered by the shared lock and `persist`'s own cross-process
test rather than by a second credential-specific one.

### R15 — P2 — Default diagnostics record full content indefinitely

**Evidence: source-confirmed.** CLI `runtime/bootstrap.rs:64` defaults to
`pluto=debug`, and `:543` uses `tracing_appender::rolling::never`.
`providers/openai.rs:217`, `:226`, and `:236` log complete assembled tool
arguments, reasoning, and response chunks; `:381-387` logs complete HTTP error
bodies. These are separate copies of conversation/source material.

**Why this is an issue:** routine diagnostics retain private source and
potentially secrets embedded in tool arguments or echoed by a provider.
Per-chunk records amplify disk use and have no retention bound. Redacting
credential types does not sanitize arbitrary response strings. This conflicts
with the practical expectation that diagnostic logs are safe to attach.
The [OWASP logging guidance](https://cheatsheetseries.owasp.org/cheatsheets/Logging_Cheat_Sheet.html#data-to-exclude)
also distinguishes useful operational metadata from sensitive payloads.

**Fix:** default to structured lifecycle metadata, counts, latency, identifiers,
and bounded error categories. Make payload logging a conspicuous opt-in with
redaction and bounded retention. Rotate and expire logs; surface dropped-log
statistics if reliable diagnostics are part of the contract.

**Acceptance:** exercise a stream and provider rejection with fake sensitive
content. Verify ordinary logs contain useful diagnostics without that content;
test the configured retention bound and the explicit diagnostic opt-in.

**Status: fixed (4aeaf30).** The default filter is `pluto=info`, not `pluto=debug` —
debug is where payload-adjacent detail lives, so a default that recorded it
made every install keep a second copy of its conversations. The log now
rotates daily and keeps seven files instead of growing one for the life of the
install. `providers::payload_logging_enabled` gates tool arguments, reasoning,
response chunks and provider error bodies behind `PLUTO_LOG_PAYLOADS`; without
it those sites log sizes, names and finish reasons instead of content, so a
report still has something to go on. `docs/CONFIGURATION.md` and the config
template say what the log holds and what the opt-in adds.

Guard: `stream_payloads_stay_out_of_the_default_log` drives the real parser
over content, reasoning and tool-argument chunks with a capturing subscriber
at TRACE, asserts the sentinel is absent and that the tool name and lifecycle
line are still there. It fails when any of the payload sites logs
unconditionally again. The capture helper moved to `log_capture` and is shared
with the R01 credential tests.

Not covered by a test: the seven-file retention bound and the opt-in's *on*
path — both are `tracing_appender` configuration and an env-var read, asserted
by inspection rather than by driving a week of logs.

### R16 — P2 — Sensitive state lacks a consistent private-file policy

**Evidence: source-confirmed.** Credential storage explicitly sets `0600`
(`credentials.rs:167-174`), but bootstrap creates `~/.pluto` using ordinary
`create_dir_all` (`runtime/bootstrap.rs:53`), SQLite uses
`create_if_missing(true)` without a private-directory policy
(`store/sqlite.rs:101-104`), and log initialization similarly creates ordinary
directories/files. Provider append writes a new temporary config using
`fs::write` (`config/provider_section.rs:152-158`) and does not preserve a
restrictive mode on the replaced config.

**Why this is an issue:** on systems with traversable parent directories and
ordinary permissive umasks, other local users can read transcripts/logs.
Transcripts include file contents. Replacing an owner-only config can also
broaden its permissions; inline credentials are still supported. Actual
exposure depends on the user's parent-directory permissions, so this is not a
claim that every macOS account exposes these files.

**Fix:** centralize private state-directory creation (`0700` on Unix) and
owner-only sensitive-file creation (`0600`), including database sidecars and
logs. Preserve existing restrictive config permissions on atomic replacement.
Use the corresponding platform ACL strategy where supported; document the
supported platforms rather than claiming Unix modes cover them all.

**Acceptance:** create an isolated installation under a permissive umask and
inspect directory, database, sidecar, log, and config modes. Start with a
`0600` config and add a provider; it must remain private.

**Status: fixed (f93aeca), completed in ae13842 and 69d65a7.** Routing every
atomic write and lock through `create_private_dir` on the destination's parent
went too far in one direction and not far enough in another. Too far: writing
one private file narrowed an existing caller-owned directory to `0700`,
revoking access to every unrelated file beside it — and, through a directory
symlink, to the target's contents. Not far enough: the same parent handling
called `fs::metadata` on the empty string that `Path::parent` returns for a
bare relative name, so `credentials.toml` failed `NotFound` however writable
the working directory was. `ae13842` splits `ensure_directory` (generic
destinations, existing modes preserved) from `create_private_dir` (roots Pluto
owns) and normalizes the empty parent in one helper. That split then exposed
that the headless path had no explicit provisioning of `~/.pluto` at all and
was relying on the side effect; `69d65a7` provisions it. See F04, F05 in
`REMEDIATION_REVIEW.md`.

`persist::create_private_dir` is the one place a state
directory is made: `~/.pluto` (bootstrap and ACP), the log directory, and
every parent `persist` writes into. It narrows an existing directory as well
as creating a new one — an install from before this policy is exactly the case
that otherwise never gets fixed. `restrict_database_files` sets the session
database and its `-wal`/`-shm` sidecars to `0600` after migration, warning
rather than failing if it cannot. `ensure_config_file` creates `config.toml`
with `0600` at open time rather than chmod-ing a live file, and R13's
`preserved_mode` keeps a restricted config restricted across every atomic
replacement.

Guards: `mock_headless::an_installation_is_private_under_a_permissive_umask`
runs the real binary under `umask 000` — the developer's own 077 would make
every directory owner-only regardless, so the test would pass for the wrong
reason — and checks the directory, the config and the database files. It fails
when the narrowing is removed. `persist::tests::a_state_directory_is_owner_only`
and `a_restricted_file_stays_restricted_across_an_update` cover the unit
claims.

Windows has no equivalent policy: the mode calls are `#[cfg(unix)]` and no ACL
strategy is implemented, so the private-state claim is Unix-only.

### R17 — P1 — Rust 1.85 is an incorrect installation promise

**Evidence: source-confirmed from pinned dependency manifests.** Workspace
`Cargo.toml` declares `rust-version = "1.85"`, inherited by all three crates;
the README advertises Rust 1.85+. `pluto-engine` requires `sqlx = "0.9.0"`,
locked at `Cargo.lock:3687-3688`. That dependency's actual manifest declares
`rust-version = "1.94.0"`. The locked `time 0.3.47` requires 1.88. The source
also uses newer let-chain syntax, for example `providers/openai.rs:199`.

**Why this is an issue:** a user on the advertised minimum cannot build the
project. Edition 2024's minimum does not establish the dependency graph's
minimum. Testing only current stable hides the discrepancy. The
[Cargo support contract](https://doc.rust-lang.org/cargo/reference/rust-version.html#support-expectations)
includes dependency compatibility and verification on supported Rust versions.

**Fix:** either raise the declared minimum and documentation to a verified
version compatible with the entire graph, or intentionally select compatible
dependencies and syntax. The sqlx manifest proves a floor of at least 1.94;
it does not by itself prove that 1.94 builds every target. Add an MSRV CI job.
Pin release toolchains if reproducibility is a claimed property.

**Acceptance:** a clean `--locked` build/test on the newly declared minimum and
on stable, with benchmark/example targets and supported features included.
Verify the README installation command, including which binaries it installs.

**Status: fixed (baadab9).** The declared minimum is 1.94, the graph's floor rather than
the edition's: `sqlx 0.9` requires 1.94.0 and nothing on the promised 1.85
could build at all. Verified, not asserted — `cargo +1.94.0 test --workspace
--locked` was installed and run here and exited 0 — and a new `msrv` CI job
reads the number out of `Cargo.toml` and repeats it, so the declaration and
the evidence cannot drift apart again. The README badge and install section
say 1.94 and that `cargo install` produces a single `pluto` binary.

Not verified on 1.94: the benchmark and example targets, which the workspace
test run does not build. The stable-toolchain side of that is covered by the
`full-gate` job's clippy step (R18), which does compile them.

### R18 — P2 — The advertised full/deep gates omit the build the project says must pass

**Evidence: source-confirmed.** `.github/workflows/ci.yml` invokes only
`cargo xtask fast` on Ubuntu. `xtask/src/main.rs:39-123` builds FAST/FULL/DEEP
from per-package test commands; none runs `cargo test --workspace`. The full
and deep stages also omit the ACP test suite. Workspace Clippy compiles the
unified graph but does not execute its tests. The release workflow runs
workspace tests on Linux; its macOS job only builds/packages.

**Why this is an issue:** `cargo xtask full`, documented as the pre-landing
definition of green, misses the exact feature-unification failure class called
out in `AGENTS.md`. PR CI does not execute the real HTTP/tmux suites, and no
workflow shown tests macOS-specific sandbox behavior. Release-time discovery
is too late for a merge gate. This is a missing guarantee, not a claim that
the current workspace test fails—it passes.

**Fix:** include workspace tests in the shared full gate and run it in required
CI on supported OSes, installing tmux and the intended sandbox backend. Keep
fast as an early signal if useful. Run Linux containment tests, macOS terminal
and Seatbelt tests, TUI feature/example checks, and the relevant heavy sweep
under an explicit CI policy. Add a declared-minimum compiler job (R17).

**Acceptance:** inspect executed commands, not just job names. Introduce a
temporary workspace-feature-sensitive failing assertion and confirm the
required job rejects it; restore afterward. Check that missing required
platform tooling fails rather than silently bypassing containment coverage.

**Status: fixed (c5a388a).** `cargo xtask full` now begins with
`cargo test --locked --workspace` — the build that ships, and the one feature
unification changes — and ends with the ACP suite, which neither stage ran.
CI runs `cargo xtask full` rather than `fast`, on `ubuntu-24.04` *and*
`macos-15`, installing tmux on both so the real-terminal suite's
skip-unless-`CI` check has something to find. That also puts the macOS
Seatbelt tests in required CI for the first time.

Running the extended gate locally surfaced a pre-existing clippy failure in
`event_loop.rs` that only the bench-feature invocation reports — evidence for
the finding itself, since that invocation was in `xtask` but never in CI. It
is fixed here.

Not done: the negative test the acceptance asks for — introducing a
feature-sensitive failure and confirming the required job rejects it — needs a
CI run to observe, and nothing here can execute one. The commands are stated
rather than proven.

### R19 — P2 — CRLF agent files are parsed with incorrect byte offsets

**Evidence: reproduced through `AgentCatalogBuilder::with_file`.**
`agent/markdown.rs:124-150` iterates with `str::lines` but advances the byte
cursor by `line.len() + 1`. `lines` removes CRLF terminators, so a CRLF source
requires two bytes, not one. The closing-fence/body slice consequently moves
to the wrong position.

```text
LF:   +++\nname = "lf"\n+++\nReview prompt.\n
      => Some("Review prompt.")
CRLF: +++\r\nname = "crlf"\r\n+++\r\nReview prompt.\r\n
      => invalid frontmatter in agent file .../crlf.md
```

**Why this is an issue:** valid agent definitions saved by an editor using
Windows line endings cannot be loaded, even on macOS/Linux. With directory
discovery, one such file can prevent startup (R20).

**Fix:** compute offsets from the original bytes, for example using
newline-inclusive slices, and explicitly handle LF/CRLF fences. Preserve body
bytes according to the documented prompt contract rather than normalizing
unintentionally.

**Acceptance:** load equivalent LF, CRLF, and mixed-ending files through the
catalog entry point. Cover Unicode before the fence, a BOM, final newline
presence/absence, and exact prompt content.

**Status: fixed (c48f88d).** `split` iterates with `split_inclusive('\n')` instead of
`lines`, so each piece carries its own terminator and the byte cursor is exact
for LF and CRLF alike. The closing fence's terminator is consumed by the piece
itself, which also removes the `strip_prefix('\n')` that silently emptied the
body of a CRLF file. `line_offset` is gone with its only caller.

Guards: `line_endings_do_not_change_what_is_parsed` loads LF, CRLF and mixed
files through `parse` and asserts the same result;
`split_returns_the_body_after_the_fence_for_either_line_ending` pins the exact
frontmatter and body bytes for both endings, with and without a trailing
newline, and for an empty body. Both fail with the `lines`-based scanner
restored. The existing BOM test still covers that case.

`parse` trims the body's ends before it becomes the prompt, so "byte for byte"
holds at `split`, not at the spec; interior whitespace is covered by
`the_body_keeps_its_interior_blank_lines`.

### R20 — P2 — One invalid discovered agent prevents use of every healthy agent

**Evidence: source-confirmed.** `agent/catalog.rs:235-268`,
`with_directory`, propagates the first per-file load/insert error with `?`.
CLI `runtime/bootstrap.rs:313-326`, `load_agent_catalog`, propagates it into
startup. Previously added built-ins and valid sibling files are unavailable.

**Why this is an issue:** editing an unused agent file can prevent launching
the default agent. Provider construction already demonstrates a better
per-entry-failure contract. This also violates the repository's instruction
that one unusable configurable entry must not discard usable neighbors.

**Fix:** return a catalog plus typed per-file failures for automatic discovery.
Surface the failures in startup/picker diagnostics and fail only if the
requested selection cannot be resolved. An explicitly requested `--agent-file`
should remain a hard failure when invalid; keep duplicate/reserved-name
handling explicit and deterministic.

**Acceptance:** start the CLI with built-ins, a valid custom file, and a corrupt
unused file. The valid choices must remain usable and the corrupt path must be
reported. Explicitly selecting the bad file must fail clearly.

**Status: fixed (e6afa91).** `with_directory` collects `AgentLoadFailure` per file
instead of propagating the first error, mirroring `ProviderFailure`.
Startup logs each one and prints it to stderr, then carries on. `with_file`
is unchanged and still fails hard: a file the user asked for cannot be
silently skipped, because that would run a different agent than the one
requested.

This also changes two existing contracts deliberately: a reserved or duplicate
name in the *discovered* directory is now a reported refusal rather than a
fatal one. Which definition stays live is unchanged and still deterministic —
the first inserted wins — and both tests were rewritten to assert that rather
than deleted.

Guards: `one_unloadable_file_does_not_discard_the_agents_beside_it` covers a
malformed file and a reserved name together (the two failures come from
different functions), `an_explicitly_requested_file_still_fails_loudly` covers
the other half, and
`tmux_interrupts::a_corrupt_agent_file_does_not_stop_the_session_starting`
launches the real TUI with a corrupt and a healthy file in an isolated home.
All fail with the propagating loader restored.

The tmux test is the frontend one because `pluto run` never reads
`~/.pluto/agents` at all — worth knowing, and separate from this finding.

### R21 — P2 — The virtual terminal is not a reliable Unicode oracle

**Evidence: reproduced against the existing independent `vt100` dependency.**
`pluto-tui/src/term.rs:175-217` stores one scalar per cell and advances by
`character_width.max(1)`. A combining character therefore consumes a column.
Writing the same `e\u{0301}x` into both emulators produced:

```text
VirtualTerminal column: 3
vt100 column: 2
```

**Why this is an issue:** the test/backfill terminal claims real-terminal
semantics but can certify incorrect geometry or reject correct behavior for
ordinary decomposed text. Width helpers elsewhere treat combining marks as
zero-width, so the model and oracle disagree. This is evidence of a test-oracle
defect, not proof that every Unicode UI path currently renders incorrectly.

**Fix:** represent a cell's base character and combining sequence, or use the
independent emulator for fidelity assertions while retaining the simpler
model only for explicitly limited structural properties. Keep cursor and cell
semantics consistent across input, wrapping, and test backends.

**Acceptance:** compare combining marks, wide glyphs at margins, variation
selectors, and representative emoji sequences with an independent emulator
and selected real-terminal tests. Add Unicode cases to the repaint property
generator, and verify a relevant width mutation causes a failure.

**Status: fixed (8a016eb), completed in ae13842, and it found a shipped bug.**
One branch of the repaired `attach_mark` still disagreed with the terminal: a
combining mark with no base before it was given a cell of its own and advanced
the cursor, putting every later column on that row one to the right of where
`vt100` puts it. Every comparison fixture wrote a base before the mark, so none
of them reached it. `ae13842` discards the mark, as `vt100` does, and adds the
leading-mark cases. An oracle cannot buy text preservation with a column that
does not exist. See F07 in `REMEDIATION_REVIEW.md`.

`VirtualTerminal`'s cell became
a base character plus its combining marks, with a `None` base marking a
double-width continuation column. A zero-width mark now attaches to the
character before it and does not advance the cursor.
`combining_marks_agree_with_an_independent_emulator` checks cursor column and
contents against `vt100` for combining marks, stacked marks, a mark on a
wide base and wide-only text; `a_written_row_is_as_wide_as_str_width_says`
checks the same rows against the width helper the layout consults. Both fail
against the old model with exactly the 3-versus-2 disagreement the review
measured.

Unicode then went into the sweep's generator — a combining acute among the
pushable characters, and decomposed, wide and emoji-with-variation-selector
strings among the text steps — and the sweep immediately failed: a frame line
reached the terminal's final column, the wrap-pending state the geometry
exists to avoid. The cause was width measured per character. An emoji
presentation sequence is two columns while its base and variation selector
measure 1 and 0 apart, so every per-character wrapper undercounted it and the
frame, which measures the finished string, then reported a row wider than its
budget. `text::WrapState` and `markdown`'s `hard_wrap`, `hard_wrap_spans` and
`str_width` now measure grapheme clusters against `UnicodeWidthStr`.
`regression_seeds::an_emoji_presentation_sequence_does_not_overflow_the_frame`
records it and fails under a per-character mutation of `str_width`; the
proptest regression seed is committed with it.

Not done: real-terminal (tmux) Unicode cases. The oracle and the layout now
agree with `vt100`; none of that has been checked against a live terminal.

### R22 — P3 — TUI reset colors encode invalid SGR parameters

**Evidence: reproduced.** `pluto-tui/src/render.rs:248-277` always prefixes
foreground/background values with `38;`/`48;`, while `sgr_color(Color::Reset)`
returns `39`. Encoding a style with both reset colors produced:

```text
\x1b[48;39m\x1b[38;39mx\x1b[49m\x1b[39m
```

**Why this is an issue:** `39` and `49` are standalone reset parameters, not
extended-color operands. Public callers requesting terminal defaults can
inherit previous colors or receive terminal-dependent rendering. The pinned
Crossterm 0.29 source, `style/types/colored.rs:105-119`, handles these reset
cases separately. No shipped-theme failure was established.

**Fix:** encode Reset directly as `39` for foreground and `49` for background,
or reuse the dependency's verified color encoder while preserving the intended
semantic styling contract.

**Acceptance:** assert encoding and terminal state for each Color variant,
especially foreground/background Reset following a nondefault color. Compare
with Crossterm output; keep this separate from screenshot-only goldens.

**Status: fixed (8e5144a).** `sgr_foreground` and `sgr_background` handle `Color::Reset`
before the `38;`/`48;` introducer, emitting the standalone `39` and `49`.
`sgr_color` keeps its `Reset` arm — now unreachable through those two — so
adding a `Color` variant is still a compile error at that site rather than a
silent catch-all.

Guard: `a_reset_colour_encodes_as_the_standalone_default_parameter` asserts
the exact bytes and fails with the introducer restored.
`a_reset_after_a_colour_returns_the_terminal_default` drives `vt100` and pins
the intended end state, but it is recorded in the test itself as *not*
discriminating: `vt100` recovers the default from the malformed `38;39` too.
The byte assertion is the guard.

Not done: a per-variant sweep over every `Color`, and a comparison against
Crossterm's own encoder output.

### R23 — P3 — Provider wire types are exposed as public engine API

**Evidence: source-confirmed design debt.** `providers/mod.rs:5-10` publicly
re-exports `eventsource_stream` and exposes `openai_types` and `utils`.
`SseStreamParser` at `:235-238` publicly depends on the external SSE event
type. The wire DTOs in `openai_types.rs` are public. The engine already has the
smaller domain boundary `LlmProvider` / `TokenStream` / `StreamEvent`.

**Why this is an issue:** downstream consumers can depend on provider parsing
details that do not belong to the provider-neutral engine contract. Changing
an adapter or dependency then becomes public API churn. It contradicts the
repository's stated rule that protocol DTOs remain private. This is API
coupling, not an observed runtime failure or a request to support more vendors.

**Fix:** make adapter DTOs, assemblers, and SSE plumbing private or crate-visible.
Keep only construction APIs and domain interfaces public unless a concrete
external extension use case requires a deliberately versioned parser API.
Move parser tests inside the adapter as needed instead of exposing internals
solely for testing.

**Acceptance:** build every workspace consumer and public example after reducing
visibility. Inspect generated public documentation and ensure implementing a
new `LlmProvider` does not require knowledge of another adapter's wire types.

**Status: fixed (33b1eee).** `openai_types`, `utils` and the `eventsource_stream`
re-export are `pub(crate)` unless the new `wire-types` feature is on, which it
is not by default. The feature exists for one stated reason — Pluto's own mock
harness serves the OpenAI wire format, and one test feeds its output to the
real parser — and `pluto-cli` enables it explicitly; nothing in the product
reads those types. The engine dev-depends on itself to give its own
integration tests the same feature, since integration tests link the library
as an external crate.

Verified against a scratch downstream crate rather than by reading the source:
with default features it can name `LlmProvider`, `StreamEvent`, `TokenStream`
and `ProviderError`, and `providers::openai_types` and
`providers::eventsource_stream` both fail to resolve. The whole workspace
builds with the feature on, and `cargo test -p pluto-engine
--no-default-features` passes with it off.

`SseStreamParser` stays `pub` — `openai` implements it and that module is
public for construction — but it is documented as adapter plumbing rather than
part of the provider-neutral contract. Implementing a new `LlmProvider` needs
`LlmProvider`, `TokenStream` and `StreamEvent`, none of which mention it.

### R24 — P3 — Zero-width truncation still emits a visible character

**Evidence: reproduced.** `pluto-tui/src/text.rs:309-325`, `truncate_plain`,
reserves the ellipsis with `saturating_sub(1)` but appends it even when the
original budget is zero. `truncate_plain("a", 0)` returns `"…"`.

**Why this is an issue:** the public helper promises output no wider than its
budget, but a zero-column layout still receives a one-column glyph. Consumers
using saturating layout arithmetic can therefore write beyond an exhausted
region. A particular shipped CLI screen failure was not established.

**Fix:** return empty output for a zero budget and define behavior for widths
smaller than a glyph. Keep the same budget contract across plain and styled
truncation helpers.

**Acceptance:** assert display width never exceeds the requested width for
zero, one, and narrow budgets, including wide and combining characters. Drive
the public helper and retain a named zero-width regression.

**Status: fixed (086a9a3).** `truncate_plain` returns empty for a zero budget instead of
reserving the ellipsis's column out of nothing and then appending it anyway.
Writing the guard as one contract over all three helpers found that
`truncate_middle_spans` overflowed too, for the R21 reason — `take_span_prefix`
and `take_span_suffix` measured per character — so those and `truncate_middle`
now measure grapheme clusters against `UnicodeWidthStr`, like the wrapper.
Building a reversed half by pushing characters and reversing at the end would
have split a cluster; both suffix paths insert at the front instead.

Guards: `no_truncation_helper_exceeds_its_budget` asserts every budget from 0
to 7 over plain, wide, decomposed and emoji-presentation text for all three
helpers, and `a_zero_width_budget_produces_no_output` is the named zero-width
regression. The first reports `truncate_plain("a", 0) = "…"` with the
`saturating_sub` restored — the exact value the finding names.

## Handoff order and completion criteria

Suggested work order, with separate focused changes:

1. **Credential and trust boundaries:** R01–R06 and R16. R02's provider reload
   fix must update policy and registry as one operation. Keep macOS and Linux
   security evidence separate.
2. **Filesystem lifecycle and resource safety:** R07–R10. Design worker
   ownership and commit/cancellation semantics before changing tool code;
   otherwise resource-limit fixes can still leave post-cancel side effects.
3. **Provider protocol and persistence:** R11–R15. Distinguish tolerant startup
   reads from mutations, transport completion from model completion, and
   durable state from diagnostic copies.
4. **Release gates:** R17–R18. Do this early enough that all subsequent fixes
   receive the stronger verification rather than fixing CI last.
5. **Portability and public API:** R19–R24.

For each implementation: state the module boundary, extension point, and
failure behavior before editing; add a test at the actual boundary crossed;
prove the test fails against the original defect and at least one relevant
code-derived mutation; restore the mutation; run the applicable crate gates
and workspace tests. A unit test of an extracted predicate is not a substitute
for a subprocess/restart/terminal test when that is where the bug is visible.

Keep this document as a snapshot review. Mark each finding fixed with its
commit and verification evidence, or explicitly accept the risk with a
documented product constraint. Do not close an item because a nearby helper
test passes. Older findings in
`docs/plans/ARCHITECTURE_CODE_QUALITY_REVIEW.md` are historical and were not
blindly carried forward.

## Additional investigation limits

- The symlinked fake `~/.ssh` read was denied by Seatbelt. This review does
  **not** report a symlinked-credential read escape based merely on the profile
  strings.
- Network access in the bash sandbox is intentional and documented. Its
  presence alone is not a finding. The issues concern authority retained
  outside the advertised filesystem/tool execution boundary.
- SQLite transactions/migrations, per-path locks, atomic rename, and
  `SecretString` are useful existing protections. Their presence does not
  establish cancellation, confidentiality, or check/use guarantees they were
  not designed to provide.
- A dependency advisory/license audit and a full history secret scan remain
  release tasks. The limited scan above does not justify “no vulnerabilities”
  or “no secrets” claims. No actual user credentials were read for these probes.
- Benchmarks, exhaustive small-terminal/Unicode behavior, hostile Linux
  namespaces, and crash/power-loss persistence need follow-up evidence. The
  passing gates establish only the exercised contracts.
