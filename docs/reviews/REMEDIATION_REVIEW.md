# Remediation branch review

## Status

All seven findings are fixed, in `ae13842` and `69d65a7`. What follows is the
review as written; the record of how each fix was verified is in
[Remediation of these findings](#remediation-of-these-findings) at the end.

Reviewed `d4a4092..edfd890` on
2026-09-07, covering the remediation of `PUBLIC_RELEASE_REVIEW.md` in
`pluto-engine`, `pluto-cli`, `pluto-tui`, and their build/test configuration.
Line references below refer to `edfd890`.

The branch materially improves the project, but the statement that only R05
and R10 remain open is not supported by this review. Seven actionable findings
follow. Some are regressions; others are defects retained by fixes marked
complete. They are distinguished explicitly. Passing the existing tests does
not close these findings.

R05's Linux isolation work and R10's filesystem path check/use race remain
acknowledged limitations, not newly discovered findings here. This review did
not execute Linux containment tests.

## Verification

The following checks passed independently at the reviewed revision:

- `cargo test --workspace --locked`, including the real-HTTP and tmux suites.
- `cargo fmt --check`.
- `cargo clippy --workspace --all-targets --features bench -- -D warnings`.
- `cargo test -p pluto-tui --all-features --all-targets` (109 tests and the
  independent example's test).
- `PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants`.
- `git diff --check` before adding this report.
- Offline `cargo check -p pluto-engine --offline --locked` inside the branch's
  actual macOS Seatbelt profile. The narrowed cache list did not break this
  tested build. An additional disposable dependency-free crate also built.

I did not rerun the complete `cargo xtask full` wrapper, the MSRV toolchain,
Linux CI, or every remediation commit's claimed mutation experiment. No
performance benchmark was run. Those results must not be inferred from the
checks above.

Focused probes below used current compiled libraries, isolated fake state,
and, for F01, the actual CLI shutdown helper included from source. They are
diagnostics, not committed regression tests. Scratch sources and executables
remain locally in `/private/tmp/pluto-remediation-review.CHpwOS`; the procedures
and observed outcomes below are sufficient to reconstruct them elsewhere.

## F01 — P1 — Shutdown can abort the new mutation drain

**Related finding:** R08, incompletely fixed.

**Locations:** `pluto-engine/src/agent/runner.rs:1421`,
`pluto-engine/src/tools/context.rs:367`,
`pluto-cli/src/runtime/session.rs:245` and `:257`.

**Evidence:** the actor now waits on `MutationSupervisor::settle()` before
finishing shutdown. However, `RuntimeSession` still aborts that actor after
500 ms. Aborting the future waiting on `TaskTracker::wait()` does not abort
the tracked blocking workers.

A deterministic composition probe registered a blocking worker with the real
supervisor, parked it behind a release barrier, spawned `settle()`, and passed
that task through the actual `session::join_or_abort` implementation:

```text
shutdown report: Aborted, worker finished: false, committed: false
committed after shutdown returned: true
```

The worker stood in for a mutation past its final cancellation check; this was
not a real-filesystem race reproduction. The source connects precisely that
state to the real tools: once past the check, a write/edit completes its commit
even when cancellation arrives. Slow storage can keep it in that state longer
than the CLI's shutdown allowance.

**Why this matters:** session shutdown can finish and terminal cleanup can run
while a file mutation remains live. Runtime teardown may subsequently wait
for it; that does not make the session-level completion claim correct. The
abort-on-drop comments in `session.rs` are no longer a sufficient ownership
argument for these blocking workers. Actor error exits also bypass the three
new explicit `settle()` calls and need an audit.

**Fix:** put final mutation draining under session-level ownership that survives
actor abort/error. Stop and join the async producers first, then await all
registered filesystem commits before reporting shutdown complete. If bounded
shutdown is required, use a killable worker-process boundary or expose an
explicit still-running state; aborting a Tokio waiter cannot provide both a
hard deadline and proof that blocking work has stopped.

**Acceptance:** drive actual session shutdown with a filesystem worker parked
immediately before/after its commit boundary for longer than 500 ms. Assert
that shutdown cannot report completion before the worker is settled and that
no filesystem change occurs afterward. Cover actor failure as well as quit.
Existing pre-cancelled-tool and direct-supervisor tests do not cross this
outer shutdown boundary.

## F02 — P2 — OpenRouter's documented error frames still complete successfully

**Related finding:** R11, incompletely fixed.

**Location:** `pluto-engine/src/providers/openai.rs:133`–`:142`, with the
finish-reason fallback later in `parse_event` and the new `on_eof` method.

**Evidence:** `stream_error_message` deliberately returns `None` whenever a
frame contains `choices`. OpenRouter documents mid-stream errors containing
both a top-level `error` and `choices`, with `finish_reason: "error"`.
See the primary [OpenRouter streaming documentation](https://openrouter.ai/docs/api_reference/streaming#errors-after-the-response-is-committed-mid-stream).

Feeding this reduced documented shape to the real parser reproduces the bug:

```json
{"error":{"code":"server_error","message":"Provider disconnected unexpectedly"},"choices":[{"index":0,"delta":{"content":""},"finish_reason":"error"}]}
```

```text
parse_event: Ok([])
on_eof: Ok([Done { stop_reason: EndTurn, usage: None }])
```

**Why this matters:** an actual supported provider's failure is presented as an
empty or partial successful answer. The new EOF handling accepts the error
finish reason as proof of success. The existing regression test only supplies
an error envelope without `choices`, excluding the production protocol shape.

**Fix:** recognize a non-null error envelope independently of the presence of
`choices`; explicitly handle `finish_reason: "error"` as failure. If another
vendor genuinely uses an innocuous field called `error`, model that verified
vendor-specific exception rather than exempting every chunk with choices.

**Acceptance:** send the documented shape through a real HTTP stream, both as
the first event and after partial text, with EOF and with `[DONE]`. Assert the
turn fails, partial text remains available, and the provider's failure is
reported. Preserve successful stop/tool-call and usage-only compatibility.

## F03 — P2 — First launch makes its migration instruction impossible to follow

**Related finding:** R06, regression in the replacement upgrade workflow. The
removal of automatic repository-policy import is correct and should remain.

**Locations:** `pluto-cli/src/runtime/bootstrap.rs:58`–`:59`,
`pluto-cli/src/runtime/headless.rs:716`,
`pluto-cli/src/runtime/config.rs:39`–`:44`.

**Evidence:** startup detects `pluto.toml`, creates the default global config,
and tells the user to run `pluto config migrate`. Migration refuses whenever
that global config exists. In an isolated HOME containing no global config,
with `pluto.toml` in the working directory, two real CLI invocations produced:

```text
pluto run
  ... Run `pluto config migrate` to review and import it.
  ... model is required ...

pluto config migrate --yes
  .../.pluto/config.toml already exists; nothing to migrate
```

The first invocation intentionally omitted runtime arguments: config creation
and the notice happen before the missing-model error. Interactive bootstrap
has the same ordering.

**Why this matters:** existing users following the upgrade instruction cannot
recover their old configuration through the offered workflow. Re-running
without `--yes` cannot even display the review. Manual deletion/replacement is
the only workaround currently implied, and can lose newly added settings.

**Fix:** provide an explicit review-and-merge migration into an existing config,
or retain a distinguishable pristine-default state eligible for a confirmed,
locked migration. Do not restore automatic import or silently overwrite an
edited global config. Make the startup instruction match the available path.

**Acceptance:** launch once with only a legacy config, then run the advertised
review and confirmed migration in separate processes. Verify imported values
and refusal/merge behavior when the global config has since been edited.

## F04 — P2 — Generic persistence silently changes unrelated directory permissions

**Related finding:** R16, regression introduced by the shared helper.

**Locations:** `pluto-engine/src/persist.rs:45`, `:119`, `:152`–`:154`;
callers include public `credentials::store`, `CliState::store`, and
`ensure_config_file` APIs accepting caller-selected paths.

**Evidence:** `write_atomic` and `lock` call `create_private_dir` on every
destination parent, including an existing directory not owned by Pluto. That
helper changes a directory with any group/other permissions to `0700`.
Writing fake credentials to an absolute path inside a disposable existing
`0755` directory produced:

```text
parent before: 755
parent after: 700
```

**Why this matters:** saving one private file can revoke access to every sibling
file in a shared project/config directory. The public path-taking API does not
establish ownership of its parent. Following directory symlinks broadens the
same unintended permission change to their targets. A file operation must
not silently privatize an arbitrary caller-owned directory.

**Fix:** separate atomic-file persistence from provisioning known Pluto-owned
state directories. Apply directory narrowing explicitly at `~/.pluto` and
the owned log/state roots. For generic destinations preserve existing parent
permissions and protect the file itself; if a private parent is mandatory,
validate/refuse with a clear error instead of changing unrelated access.

**Acceptance:** persist under an existing shared directory and a directory
symlink; verify their modes remain unchanged and the written file is private.
Separately retain tests that old, overly permissive Pluto-owned roots are
narrowed.

## F05 — P2 — Bare relative filenames now fail in persistence APIs

**Related finding:** R13/R16, regression introduced by directory metadata checks.

**Locations:** `pluto-engine/src/persist.rs:118`–`:119` and `:152`;
the same parent handling occurs in `lock` and `ensure_config_file`.

**Evidence:** `Path::new("credentials.toml").parent()` is `Some("")`, not
`None`. The fallback to `"."` therefore does not run. On Unix the new
`fs::metadata("")` fails, even with a valid, writable current directory.
Calling the actual public credential writer in an isolated cwd returned:

```text
credentials::store("relative-credentials.toml", &fake_credentials)
Err(Write { ... NotFound, message: "No such file or directory" })
```

**Why this matters:** valid bare relative output paths fail in the library and
CLI persistence helpers. Absolute-path-only fixtures hide this API regression.
The shipped default config paths are absolute, so this is not a claim that
ordinary default startup fails.

**Fix:** normalize absent *and empty* parents to `"."` in one shared helper.
Apply F04 at the same time: normalizing the path must not turn the failure
into an unintended chmod of the current working directory.

**Acceptance:** test bare filenames, `./filename`, nested relative names, and
absolute paths for atomic writes, locked updates, and config creation. Assert
both successful persistence and unchanged cwd permissions.

## F06 — P2 — Whole-state replacement loses other workspaces' agent selections

**Related finding:** R13, retained concurrency gap, not a newly introduced race.

**Location:** `pluto-cli/src/state.rs:64`–`:71`; affected data is
`last_agent_by_workspace`, written by `touch_agent` at `:86`.

**Evidence:** the new comment justifies omitting a lock on the premise that the
worst loss is MRU ordering. This file also stores which agent should launch for
each workspace. A deterministic public-API probe loaded the same empty state
twice, selected `plan` for workspace A in one copy and `build` for workspace B
in the other, then stored both. The final state contained only B's mapping.
Two long-running sessions exhibit this stale-snapshot ordering without writes
even needing to overlap.

**Why this matters:** activity in one project silently forgets another project's
last agent and changes its next startup selection. This is more than cosmetic
MRU ordering. Atomic rename prevents truncation but cannot merge snapshots.
Locking only the existing whole-snapshot `store` would also be insufficient.

**Fix:** persist the selection operation, not the session's entire stale state.
Read under the shared lock, update the named workspace and relevant MRU entry,
and atomically replace. Define conflicts for simultaneous changes to the same
workspace, preserving unrelated workspace keys.

**Acceptance:** two independent processes load before either writes, then save
different workspace selections. Reload and assert both mappings survive; also
test a model-only update cannot remove another process's workspace mapping.
Correct the R13 disposition's MRU-only justification.

## F07 — P3 — The repaired virtual terminal still invents a column for leading marks

**Related finding:** R21, incompletely fixed oracle behavior.

**Location:** `pluto-tui/src/term.rs:220`–`:231`.

**Evidence:** `attach_mark` correctly attaches marks when a preceding base
exists, but at column zero it creates a new cell and advances the cursor.
Using `TermOp::Write("\u{0301}x")` against the current implementation and the
pinned independent `vt100` emulator gives these normalized cursor columns:

```text
VirtualTerminal: 2
vt100:          1
```

The ordinary `e\u{0301}x` control case gives column 2 in both. This is a
remaining oracle mismatch, not evidence that a shipped user-visible screen
currently crashes or renders incorrectly.

**Why this matters:** tests can still reject correct rendering or accept an
incorrect column model for input beginning with a combining mark, including
marks arriving after a cursor move. Deliberately preserving text in a made-up
cell is not terminal fidelity. The new comparison fixtures all put a base
before the mark and therefore miss this branch.

**Fix:** implement the chosen terminal's leading-mark semantics, or explicitly
limit this emulator to structural checks and use an independent backend for
fidelity assertions. Do not claim general agreement with the terminal from
base-plus-mark tests alone.

**Acceptance:** compare leading marks, marks after cursor movement/clears, and
marks at both margins against the independent emulator. Keep representative
variation-selector/emoji checks separate: emulator agreement alone is not
proof of agreement with modern grapheme-aware real terminals.

## Handoff

Address F01 and F02 before treating shutdown and provider completion as
production-safe. F03–F06 need boundary tests, not only helper assertions. F07
limits what the current Unicode oracle can certify.

For each fix, follow the repository's mutation-test rule: first make the new
test fail against this revision's behavior, implement the fix, then verify a
code-derived mutation also fails. Update the original review's dispositions
only after the relevant boundary is actually covered. Do not count the two
already-deferred security findings as newly closed by this pass.

## Remediation of these findings

Fixed in `ae13842`, with one follow-up in `69d65a7`. `cargo xtask deep` is
green: fmt, clippy, the per-crate suites, the workspace build, every target,
the acp suite, and the 1024-case repaint sweep.

Each fix was mutated and the guarding test confirmed to fail, per the
mutation-test rule above. The tree was byte-identical to `69d65a7` afterwards.

| Finding | Mutation applied | Tests that failed |
| --- | --- | --- |
| F01 | drop the session-level `settle_within` | all four `runtime::session::tests` shutdown tests |
| F01 | *code-derived*: drain before the join/abort pass rather than after | `a_mutation_started_during_shutdown_is_still_drained` |
| F02 | restore the `choices` exemption in `stream_error_message` | the three documented-shape tests |
| F02 | disable the `finish_reason: "error"` guard | `an_error_finish_reason_alone_fails_the_turn` |
| F03 | make `config_is_pristine_default` always false | `the_migration_a_first_launch_advertises_can_be_run_by_the_next_process` |
| F04 | narrow an existing parent in `ensure_directory` | both shared-directory tests, the symlink test, the cwd test |
| F05 | `parent().unwrap_or(".")` instead of the empty-parent match | `bare_and_dotted_relative_names_are_writable`, `relative_config_names_are_created_rather_than_erroring` |
| F06 | write the session snapshot in `record_agent` | `two_sessions_that_loaded_before_either_wrote_keep_both_mappings` |
| F07 | restore the invented cell for a leading mark | `combining_marks_agree_with_an_independent_emulator` and two others |
| F07 | *code-derived*: `while column > 1` in `attach_mark`'s walk-back | `combining_marks_agree_with_an_independent_emulator` |

Two results worth recording, because neither was predicted by the findings:

- F02's two halves are only partly redundant. With the envelope fix reverted,
  the turn still failed — the `finish_reason` guard caught it — but the
  provider's own message was replaced by a generic one. The tests separate the
  halves because they assert the upstream text survives, not merely that the
  turn failed.
- F04 had a second-order effect the finding did not anticipate. Removing the
  narrowing of a write's parent removed the only thing making `~/.pluto`
  owner-only on the headless path, which had no explicit provisioning of its
  own — interactive startup does it in `bootstrap`, `pluto run` reached none of
  that. Caught by `an_installation_is_private_under_a_permissive_umask` and
  fixed in `69d65a7`.

The pre-commit hook runs the `fast` tier only, which is `-p pluto-cli --lib`.
It ran neither new integration test nor the workspace build, and it passed on
the commit carrying that regression. `cargo xtask full` is the tier that
catches this class; `fast` passing is not evidence a change is landable.

R05 and R10 remain the acknowledged limitations they were. This pass did not
touch them.
