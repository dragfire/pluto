# Visor → Pluto implementation handoff

## Status — **complete, 2026-09-11**

**Phases A–G are done.** The rename shipped, the security review was integrated,
and the history rewrite ran and was verified.

The header design below records the shipped rename. Subsequent UI polish removed
model/provider labels from the root header and replaced the fixed command hint
with a session-stable randomized tip. The header now contains the wordmark,
workspace, and tip; model identity remains in the statusline and model picker.

| | |
|---|---|
| `master` before the rewrite | `3f33bd2fabac68e1a2c5fb5ef9a2c2de3b1bd728` |
| `master` after the rewrite | `f024a17623efa832a263e9c75c903355c9d02ba8` |
| Refs | **20 retained, 20 correctly mapped, none deleted** |
| Commits rewritten | 951 |
| `cargo test --workspace --locked` | 1591 passed / 0 failed / 2 ignored |

Verification, all against the live repository after the run:

- **Per-commit tree equivalence: 951 commits, 0 discrepancies.** Expected trees
  built from each original commit's own snapshot — paths, modes and blobs —
  never from the rewrite's `file_changes`, with blob ids computed locally. 0
  destination-path collisions.
- **Worktree equivalence: 0 discrepancies.** All three dirty worktrees restored
  byte for byte at their mapped commits (84 / 16 / 5 changed files, indexes
  clean), compared against independently transformed copies of the untouched
  backups.
- **`visor` survives in exactly the intended places.** 0 paths contain it. 13
  commit messages match, all protected words. In the tree: `sandbox.rs` 13,
  `paths.rs` 4, `headless.rs` 1, and nothing anywhere else outside the two
  rename documents.
- **The legacy credential denial is intact**:
  `vec![home.join(".pluto"), home.join(".visor")]` is unchanged and both the
  deny-read and deny-write blocks iterate every state root.

The one gate still open is the **published-release Harbor gate**, deliberately
deferred — see Phase F. Nothing has been released and nothing should be
published to satisfy a local gate.

Follow-ups, deliberately out of scope here and tracked at the end of Phase G:
stale tmux test sockets, `pty_capture.py`, and the `feat/acp_agents` port.

The historical record below is kept as written, including the predictions this
run disproved. Corrections are marked in place rather than edited away.

## Status at the time of planning

Phases A–E are shipped, on `feat/header_redesign`, starting from `3305adb` on 2026-09-10. Only Phase F (review) and Phase G (history rewrite) remain. The user approved **Pluto, the Outline wordmark with `>_` inside the O, and Ember**. Do not reopen logo exploration.

The legacy `visor` names still written out below are deliberate: they are what Phase G must find in history, and what section 8's exception list must classify. They are not leftovers.

The compatibility question raised during planning is settled: on 2026-09-10 the user chose a **clean break** over the planner's compatibility recommendation. Pluto always uses `~/.pluto`, ships only the `pluto` executable, and reads only `PLUTO_*` environment variables. Existing `~/.visor` installs are ignored, not migrated; their sessions, providers, agents, and preferences do not carry over, and any migration is separate work the user has not asked for. Section 4 and the acceptance cases below reflect that decision.

The clean break is total, extended on the same day to the wire formats after the user confirmed they are the only user and nothing is public. Format identifiers are a promise to whoever parses them; here that set is empty, and the sole in-repo consumer (Harbor) is renamed in the same change. So `visor.events/v{1,2}`, `visor_version`, `visor.external-runner/v1`, `visor.evaluation/v1`, `visor_release`, and `visor.release/v1` all become their `pluto` spellings, and the two schema documents are renamed with their `$id`s. Nothing is preserved for compatibility, because there is no one to be compatible with. This is the one decision to revisit the instant a second consumer exists.

Also decided 2026-09-10: `visor` must not survive in `git log` either, so a full content rewrite of all history is now part of this work as Phase G. It runs once, last, under the preconditions listed there — it is the only irreversible step in this plan.

This document scopes local implementation. It does not authorize publishing a release, renaming the hosted GitHub repository, registering domains, or rotating the user's real credentials. Keep verification isolated. Once shipped, add the outcome and move this plan to `docs/plans/done/`.

## 1. Outcome and scope

Every installation runs `pluto`, displays the approved header, uses Ember by default, and stores its state under `~/.pluto`. Internal Rust package names, crate directories, installation tooling, and the Harbor adapter use Pluto names. Existing `~/.visor` state is left untouched on disk and unread; the user re-onboards. Wire formats, schema documents and recorded fixtures are renamed too — there are no external consumers to preserve them for. The only surviving `visor` strings are in third-party names the product does not own.

Implement the whole rename in reviewable stages, not a global search-and-replace. A string may be presentation, an import, a filesystem location, a credential boundary, a protocol discriminator, or an immutable historical reference. Those require different treatment.

In scope:

- Product name, binary, Rust crates/imports, application type names and diagnostics.
- Production Outline header and Ember theme integration.
- State/config path resolution, database filename, app log locations, environment variables.
- ACP advertised implementation identity; headless and external-runner compatibility decisions.
- Release archives, installer, CI, xtask, tests/fixtures/snapshots, Python Harbor package and tooling.
- Current documentation and examples; the short exception list in section 8.
- Wire formats, schema documents and their `$id`s; recorded fixtures regenerated through their producers.
- A one-time rewrite of all git history (Phase G), including commit messages, paths and blob contents.

Out of scope: provider behavior changes, session schema redesign, new layout modes, general rendering refactors, a new plugin/configuration framework, new release platforms, paid model evaluations, and automatic user-data relocation. `repomap`, `xtask`, `mock-llm`, third-party provider identifiers, ACP versions, and ATIF versions are not product names to replace.

## 2. Locked visual specification

Canonical artifacts:

- [116-column Outline / Ember dark](../pluto-outline-header.html).
- [Shared preview renderer](../../scripts/header_ideas.py): design `2`.
- The Solid and Cut comparison boards were deleted once Outline shipped; `header_ideas.py --design 1|3` still renders them.
- [Brand decision notes](../pluto-brand-ideas.md).

Reproduce the reference with:

```sh
python3 scripts/header_ideas.py --design 2 --width 116 --theme dark --color always
```

Exact Unicode wordmark, four rows and 38 display cells per row:

```text
╭────╮  ╷       ╷    ╷  ──┬───  ╭────╮
│    │  │       │    │    │     │ >_ │
├────╯  │       │    │    │     │    │
╵       ╰─────  ╰────╯    ╵     ╰────╯
```

The O is six columns wide; `>_` is on its upper interior row with one space on each side. Preserve this optical placement, dimensions, rounded corners, two-column letter spacing, and thin strokes. No eyes, enclosing header box, separate badge, orbital mark, animations, or block-letter variant.

At 116 terminal columns, the reference has a two-cell left inset, the wordmark, four-cell gap, and four metadata rows: readable model name; provider/tier when known; home-relative workspace directory; `/ for commands`. The sample `Ling 3.0 Flash`, `OpenRouter / free`, and `~/code/pluto` are fixtures, not production constants. Do not infer that a model is free from its name.

The preview switches to a compact `PLUTO` text header below 68 columns. In production, account for the renderer's available content width and reserved last terminal column; do not copy the numerical threshold without checking that boundary. A 116-column terminal must match the selected composition. Long metadata may wrap to additional rows without stretching the lettering. Narrow layouts preserve useful model/provider/workspace context and the command hint. Production must also handle widths below the Python preview's 32-column minimum, including the existing 20-column tests and zero/tiny allocations, without panic or wrap-pending writes.

Full model IDs/session IDs leave the decorative header, but remain available through existing model/session selection and inspection surfaces. Add the smallest missing disclosure if those surfaces do not expose them. Keep the session ID in application state. The header is cemented once before restored history; model changes remain compact appended updates. It must not shrink after the first turn or acquire live token/context counts. Reflow and clear retain the root header according to existing transcript rules.

The Python ASCII rendering is the fallback reference; preserve `>_` in its O. Use an existing terminal glyph capability/selection mechanism if available. If none exists, provide one documented, minimal CLI choice, with Unicode as the default; do not invent a family of configurable logos. Monochrome rendering must retain the same shape.

### Palette and theme behavior

| Role | Ember dark | Ember light |
|---|---|---|
| Header accent | `#E08060` | `#9F3E27` |
| Header supporting text | `#AAA9A6` | `#5E5C56` |
| Preview host only | `#1C1B19` | `#E6DAC4` |
| Preview body reference | `#D8D0C0` | `#282418` |

`#9F3E27` is the approved Pluto adjustment to Ember light coral, not upstream's `#B84C30`. Attribution and the palette source are in the brand notes. The production header inherits terminal background and primary body foreground. Do not paint a branded background or hardcode the preview body color in the header. Continue using established color-disable behavior.

Implementation default: add `ember-dark` and `ember-light` to the existing theme catalog; make Ember dark the CLI default when no theme is selected. Preserve explicit bundled/custom theme choices. Use existing semantic theme roles (header accent currently uses `status`); other selected themes should style the mark consistently with their own roles. Do not force Ember colors over a custom theme. Complete the remaining Ember semantic roles through the existing theme format, maintaining error/tool/reasoning distinctions and contrast checks. This task does not authorize restyling the composer or all live UI geometry to match the illustrative Python screen.

The application selects its default in `pluto-cli/src/theme.rs` and bootstrap/config code. The generic TUI framework's existing `Theme::dark()`/`light()` fallbacks need not become Pluto-specific defaults. Keep its application independence. Ensure an installed binary can obtain bundled Ember without depending on this source checkout; inspect the existing asset-loading/fallback path, and use the existing embedding mechanism or a small generic correction if necessary.

## 3. Rename inventory

Paths here name the current checkout. Update references as directories move.

| Surface | Current anchors | Target / treatment |
|---|---|---|
| Workspace | Root `Cargo.toml`, `Cargo.lock`; four `visor-*/Cargo.toml` files | `pluto-cli`, `pluto-engine`, `pluto-acp`, `pluto-tui`; rename directories, packages, dependency keys/paths, Rust `visor_*` imports |
| Executable | `pluto-cli/Cargo.toml`, `src/main.rs`, `src/runtime/mod.rs` | Sole binary `pluto`, default-run `pluto`; `--version` says `pluto`; no `visor` entry point |
| Product symbols | `PlutoAcpAgent`, `PlutoEvent`, public/reexported references | `PlutoAcpAgent`, `PlutoEvent`; compiler-guided changes including tests, benches, examples |
| Header | `pluto-cli/src/ui/components/transcript/header.rs` | Replace boxed eyes/VISOR with approved wordmark and compact fallback |
| Header data | `ui/transcript/content.rs`, `ui/screen/session.rs`, `ui/components/transcript/render.rs`, `ui/state.rs` | Resolve model/provider/workspace at session start; render immutable presentation data |
| Header lifecycle | `ui/transcript.rs`, `ui/view/history.rs`, `ui/screen/tests.rs`, `ui/regression_seeds.rs`, `ui/header_tips.rs`, `assets/header-tips.json` | Preserve cement/reflow/clear semantics; replace random header tip with approved command hint; remove obsolete producers only once unused |
| Themes | `pluto-cli/src/theme.rs`, `src/config.rs`, `runtime/bootstrap.rs`; `pluto-tui/src/theme.rs`; `pluto-tui/themes/*.json` | Add Ember, app default selection, theme registry/studio parity and contrast verification |
| Persistent paths | `pluto-cli/src/paths.rs` and all callers | Resolve `~/.pluto` and its layout once; `~/.visor` is never consulted; see section 4 |
| Alternate entry points | `runtime/bootstrap.rs`, `acp.rs`, `headless.rs`, `providers.rs`, `models.rs`, `config.rs`; `src/bin/mock_llm.rs` | Same global path policy; preserve explicit state/database CLI overrides |
| Logs | `runtime/bootstrap.rs`, `runtime/acp.rs` | `ProjectDirs::from("", "", "pluto")`, `pluto.log`; update module-target tracing defaults |
| Sandbox | `pluto-engine/src/tools/sandbox.rs`, `tools/bash.rs`, `credentials.rs`, `runtime.rs` | Deny both roots even though only `~/.pluto` is active — legacy credentials stay sensitive; preserve fail-closed/approval behavior |
| Env configuration | `runtime/bootstrap.rs`, `ui/experiments.rs`; Harbor adapter/mock tooling | `PLUTO_*` product variables only; `VISOR_*` product variables are removed, not aliased |
| Headless records | `runtime/headless.rs`, `docs/visor.events.v{1,2}.schema.json`, schema conformance tests | Emit `pluto.events/v2` and `pluto_version`; rename both schema files and their `$id`s; regenerate recorded fixtures rather than hand-editing them |
| External runner | `pluto-engine/src/tools/bash.rs`, `tools/sandbox.rs`, `config.rs`, `docs/TOOLS.md` | `pluto.external-runner/v1`; update the handshake on both sides in one change |
| Release manifest | `release/manifest.example.json` | `pluto.release/v1`, `pluto_version` |
| ACP | `pluto-acp/src/lib.rs`, `pluto-cli/src/runtime/acp.rs`, `docs/TOOLS.md` | Implementation name `pluto`, component name `pluto-acp`, Zed example key/command `pluto`; ACP protocol unchanged |
| Installer/releases | `scripts/install-pluto-cli.sh`, `.github/workflows/release.yml` | Rename installer to `install-pluto-cli.sh`; `pluto-{linux-x86_64,macos-arm64}` archives/checksums/metadata; single binary per archive |
| Gate tooling | `xtask/src/main.rs`, `.github/workflows/ci.yml`, `.githooks`, `.cargo`, scoped `AGENTS.md` files | Update package/feature/path selectors and coupling scan root, preserve gate strength |
| Harbor package | `integrations/harbor/pyproject.toml`, `uv.lock`, `src/harbor_visor/` | `harbor-pluto-agent`, `harbor_pluto`, `PlutoAgent`, `LocalPlutoAgent`; no legacy import shim — `harbor_visor` stops resolving |
| Harbor consumers | `mock_openai/`, `internal_gate/`, `evaluation/`, `tests/` | Binary paths, imports, output names, Docker build commands, `PLUTO_MOCK_OPENAI_*` compose variables, `pluto.evaluation/v1` and `pluto_release`; regenerate recorded fixtures |
| Other tests/tools | `pluto-cli/tests/support/`, all CLI integration tests, `tests/evals/edit_file/`, preview scripts | New binary env selectors (`CARGO_BIN_EXE_pluto`), explicit Cargo commands, fixture paths and sanitized samples |
| Goldens | `pluto-cli/src/ui/view/snapshots/` and other snapshot producers | Review content, crate-prefixed filenames and source paths after crate move; preserve test identities |
| Documentation | Root/crate READMEs, `docs/CONFIGURATION.md`, `TOOLS.md`, architectures, active plans, theme/status studios | Current product/command/path examples say Pluto; retain documented exceptions and historical artifacts |

All four product crates currently set `publish = false`; no crates.io publishing or compatibility crate publication is part of this task. Preserve dependency versions/features while regenerating lockfiles. Do not rename `repomap` or `xtask`.

## 4. Path, environment, and protocol policy

### Paths: one root, no legacy lookup

| Filesystem state at startup | Active layout |
|---|---|
| `~/.pluto` absent | Create/use `~/.pluto`; database `pluto.db`; `~/.visor` is not consulted even if present |
| `~/.pluto` present | Use it; database `pluto.db` |
| `~/.pluto` is malformed, unreadable, or not a directory | Report the real path and error; there is no other root to fall back to |
| Explicit headless state directory / `mock-llm --db` | Respect the override; the database is `pluto.db` unless the override names a file |

An explicit headless state directory uses `pluto.db`; an existing `visor.db` beside it is ignored, never opened and never merged. An invalid existing database is an error, not grounds to create an empty one.

Resolve the root once at the path boundary into a small layout value with private fields and accessors, feeding config, credentials, model cache, state preferences, agents, and history together. The single-root rule makes per-file fallback impossible by construction rather than by discipline — there is no second generation of files to accidentally combine. Do not rename, copy, or dual-write any database, and do not create symlinks into `~/.visor`.

Payload filenames `config.toml`, `credentials.toml`, `models.toml`, `state.toml`, and `agents/` are unchanged inside the new root. Custom theme paths stay relative to their actual configuration directory. The older `config.toml` workspace import is dropped: do not read it, and do not introduce a replacement workspace-local config convention as part of the rename. First-run config creation still uses no-clobber semantics so two concurrent launches cannot clobber each other.

Startup emits no legacy notice, because nothing legacy is inspected — an absent `~/.pluto` is an ordinary first run. Diagnostics show the resolved path rather than a hardcoded `~/.pluto` string, since `--state-dir` and `HOME` can both move it. Documentation must state plainly that upgrading from Visor starts fresh and that `~/.visor` is left on disk untouched; a migration command, if ever wanted, is separate work.

### Credentials and sandbox

Two engine sites compute the protected root independently of each other and of the CLI, which owns state-path resolution: `tools/bash.rs`'s `visor_home()` and `tools/sandbox.rs`'s `backend()`. Both must learn the new pair; updating one and testing through the other is how a hole gets left, since each has its own `HOME` fallback to `/`. The rename must not expose `~/.pluto/credentials.toml` to an otherwise confined shell. Deny both `~/.pluto` and `~/.visor` in Seatbelt and bubblewrap, including canonicalized and symlink-resolved locations.

The `~/.visor` denial is the one place the clean break does not simplify anything, and it will look like dead code to the next reader: Pluto never reads that root, so why deny it? Because the user's old API keys are still sitting in `~/.visor/credentials.toml` after the upgrade, and a confined tool that can read them exfiltrates real credentials no less for their being stale. Say this in a comment at the denial site — a reviewer who deletes it will not otherwise be able to tell it from a leftover.

Keep engine sandbox policy in the engine; it must not import a CLI renderer or CLI path module. If resolved paths need passing, use a provider-neutral runtime input.

Preserve environment-secret filtering, configured `api_key_env` handling, owner-only credential creation, approval behavior, and lack of credential values in diagnostics. Missing sandbox capability still follows the existing approval path; a path-resolution failure must not silently permit unconfined execution.

### CLI and environment names

- Ship exactly one executable, `pluto`. No `visor` shim, no forwarding installer wrapper. A user who types `visor` gets their shell's "command not found", which is the intended signal that the tool was renamed.
- Product environment names become `PLUTO_UI_EXPERIMENTS` (`runtime/bootstrap.rs`), `PLUTO_RELEASE_URL` and `PLUTO_RELEASE_SHA256` (Harbor's `agent.py`), and the `PLUTO_MOCK_OPENAI_{IMAGE,CONTEXT}` pair that `mock_openai/run_gate.py` sets and `docker-compose.yaml` requires — rename both sides together or the compose file fails closed on a missing variable. The old `VISOR_*` spellings are removed outright: not read, not warned about, not given precedence rules.
- The Phase A audit resolved two apparent variables that are not ones. `VISOR_CACHE_DIR` appears only in `docs/plans/exploration/03-artifact-cache.md`, describing an unbuilt feature — there is no reader, so there is nothing to rename. `VISOR_URL` is the placeholder `HTTPS_IMMUTABLE_VISOR_URL` inside a `--release-url` example in Harbor's README. Renaming either as though it were live would invent production support that never existed; the remaining `VISOR_*` hits are test sentinels, whose security meaning is in what they assert, not in their spelling.
- Explicit command options still outrank environment values. Empty or invalid input follows its own validation and fails rather than falling through to anything else. Report offending variables by name only, never by value.
- Release URL and SHA256 remain a pair: accept both or neither, and reject a partial pair rather than combining one configured value with a default.
- Provider-owned names (`OPENROUTER_API_KEY`, `OPENCODE_API_KEY`, `OPENAI_BASE_URL`, arbitrary configured `api_key_env`) are untouched — they belong to the provider, not to this product. Update test-owned sentinels only where useful, preserving the tests' security meaning.
- Update default tracing targets to match the renamed Rust modules. A user's explicitly configured `visor*` log directive simply stops matching, which is consistent with the rest of the break; verify the new targets against actually emitted logs rather than assuming the rename propagated.

### Protocols and historical artifacts

The clean break reaches the wire as well. A format identifier is normally a promise to whoever parses it, which is why the planning draft preserved these; the user has since confirmed there is no second consumer and nothing published, so the promise has no holder. Rename `visor.events/v{1,2}` to `pluto.events/v{1,2}`, `visor_version` to `pluto_version`, `visor.external-runner/v1` to `pluto.external-runner/v1`, and `visor.release/v1` to `pluto.release/v1`.

Rename the discriminator and the schema document together, in one commit, and bump nothing: `pluto.events/v2` is the same shape v2 always was, so a version bump would falsely imply a format change. The schema files become `docs/pluto.events.v{1,2}.schema.json`. Their `$id`s follow the existing convention as `https://pluto.dev/schemas/pluto.events.v{1,2}.schema.json` — note that `visor.dev` was equally unregistered, so this is a JSON Schema identifier rather than a fetched URL; registering the domain stays out of scope and nothing may depend on it resolving.

Conformance tests must be run against records a real headless process emitted after the rename, not against hand-edited fixtures. Regenerate recorded fixtures through their producers; a fixture edited with search-and-replace will satisfy a renamed schema while proving nothing about what the code emits.

Harbor renames with everything else: `visor.evaluation/v1` becomes `pluto.evaluation/v1`, `visor_release` becomes `pluto_release`, and its reader is updated in the same change rather than taught to accept both. `harbor_visor.agent:VisorAgent` and `LocalVisorAgent` are removed with no shim, so that import raises `ModuleNotFoundError`; every in-repo consumer must be updated in the same change, since nothing catches a missed one at import time except the test run.

Old archives, gate results and task digests under version control are the one category that does not get rewritten: they are records of runs that actually happened under the old name, and editing them would make the evidence claim something false. They stay as-is, and the final audit classifies them as historical. Recorded *fixtures*, by contrast, are inputs to current tests and must be regenerated so they match what the renamed code emits.

`https://github.com/dragfire/visor` is the one `visor` string this checkout cannot remove on its own: the URL is correct until the owner renames the hosted repository, and rewriting links to a repository that does not answer yet would break them. The user has asked for no `visor` anywhere, so the hosted rename is now wanted rather than deferred — it is simply not a code change. Track it as an external task alongside `~/dev/visor` and the `visor-*` worktree directories, and update these URLs in the same change that the hosted rename lands, verifying each one resolves. Do not retarget them to an unverified name beforehand.

The demo GIF showed the old VISOR eyes and was deleted on 2026-09-10 along with its README embed, rather than being relabelled. A replacement, if wanted, is a fresh capture of the renamed binary.

## 5. Design boundaries before implementation

**Stable domain:** session identity/history, configured providers/models, credential semantics, approvals, existing protocols. **Brand-specific data:** display name, executable/package names, default state/log locations, default app theme, static lettering.

Keep the header renderer in the CLI. Resolve a small immutable header metadata DTO from existing model selection/catalog and workspace state before cementing it; the renderer consumes it without filesystem/env/catalog queries. Extend `LiveContent::SessionHeader` and its producer/dispatch together. Preserve accurate model-ID fallback when display metadata is unavailable and the existing `not set` behavior for unconfigured sessions. Provider-neutral metadata means no OpenRouter-specific name splitting in the renderer.

Existing extension points are the theme catalog/custom theme file and configured runtime adapters. Reuse them. Do not add a brand registry, provider implementation, or a `brand` dependency from the generic TUI framework into the CLI. A tiny shared product-name constant is reasonable only where it removes real repetition without reversing dependencies. Rust package names in Cargo, schema identifiers, and compatibility paths should remain explicit contracts rather than one universal string substitution.

Failure modes to cover: missing/unreadable HOME, conflicting roots, invalid selected data, concurrent first launch, long/missing/control-character metadata, tiny terminal width, unavailable theme asset, unknown theme, rejected external runner, mixed release env settings, broken Python entry points, and renamed binary selectors that make test harnesses skip the actual process. Use existing escaping/sanitization and display-cell APIs; do not insert untrusted path/model strings as raw terminal escapes.

## 6. Implementation sequence

### Phase A — Baseline and lock the contract

1. Read root and both scoped `AGENTS.md` files. Inspect local modifications; these design files are untracked work and must be preserved/included in the eventual handoff commit.
2. Done 2026-09-10: the user chose the clean break, and this document has been updated to match. Record the intentionally retained wire names (section 4) before performing replacements, so the final audit can tell them from misses.
3. Run baseline gates and capture pre-existing failures. Inspect `cargo xtask` definitions: the current full/deep tiers do **not** replace the explicitly required `cargo test --workspace`.
4. Inventory with case-sensitive and case-insensitive searches including dotfiles, subprocess commands, `include_str!` paths, schemas, snapshots, release metadata and Python imports. Read actual dependency APIs before introducing any new call.

### Phase B — Package identity and tooling — **done 2026-09-10**

Crates, binary, symbols, gate selectors and snapshot filenames renamed; workspace tests 1491 passed / 2 ignored, matching the pre-rename baseline exactly. `Cargo.lock` verified name-only against a normalized 538-package comparison. Deliberately left for later phases: `~/.visor` paths and `VISOR_*` variables (C), the `"VISOR"` header assertion in `ui::regression_seeds` and the theme/statusline studio filenames (D), wire formats, Harbor, and release archive names (E).

1. Rename the four crate directories/manifests and imports together; update workspace members/default-members and feature selectors such as `pluto-cli/bench`.
2. Rename the binary target to `pluto`; there is no second entry point. Update application symbol names, diagnostics, model-facing guidance (`agent/spec.rs`), and provider error help (`providers/openai.rs`).
3. Update xtask/CI/framework boundary paths, profiling/bench targets, test harness executables and `CARGO_BIN_EXE_*` lookups. Generate `Cargo.lock` through Cargo without dependency upgrades.
4. Compile all targets before changing rendering behavior so path/import failures remain easy to distinguish.

### Phase C — Paths, logs, sandbox, environment — **done 2026-09-10**

`StateLayout` replaces the per-call free functions; `migrate_workspace_config` and the `config.toml` import are deleted rather than disabled. Logs are `pluto.log` under `ProjectDirs("pluto")`, tracing defaults to `pluto=debug`, and `PLUTO_*` replaces every `VISOR_*` read including test sentinels. Both sandbox backends now take a root *slice* from one shared `protected_state_roots`, which bash and the probe share. Workspace tests 1495 passed / 2 ignored; fmt, three clippy gates and the 1024-case proptest sweep green. Deliberate `visor` keeps: the sandbox denial of the legacy root, the `paths` test proving `~/.visor` is ignored, and one comment in `headless.rs`.

1. Implement the single-root layout resolution and thread it through every startup/persistence entry point, including provider/model/config subcommands, ACP and mock replay. Delete the legacy-root and `config.toml` lookup rather than leaving it behind a disabled branch.
2. Update log application ID/filename and tracing targets. Use actual resolved paths in onboarding and provider-add success messages.
3. Update both sandbox backends with dual-root credential protection in the same phase as new Pluto storage, and comment why the inactive root is still denied. Add process-level coverage before treating this phase as complete.
4. Rename the product env variables and remove the `VISOR_*` reads. Leave `~/.visor` untouched on disk and keep protocol stdout clean.

### Phase D — Header and Ember — **done 2026-09-10**

Ember added and defaulted; the catalog is compiled in, which also fixed an installed binary having no themes at all. The Outline header replaces the eyes/box/tip: `SessionHeader` now carries a `SessionHeaderMeta` DTO resolved once at cement time, the tip catalog and its asset are deleted, and `--ascii` is the single glyph option. Both wordmarks verified byte-identical to the locked preview, with the same inset and gap. Workspace tests 1500 passed / 2 ignored; fmt, clippy, the 1024-case sweep and both tmux gates green. 16 goldens re-recorded, each diff confirmed to contain only header rows. The profiling workloads still run and were not invalidated: they exercise resize, theme-switch and palette repaint volume, none of which the header's composition changes.

1. Add Ember themes through the existing catalog; update application default and generated config comments, studios and contrast tooling together. Existing explicit theme selections stay authoritative.
2. Introduce header metadata at the producer boundary; port exact Outline rows to Rust foreground spans, then implement the compact and long-metadata layouts using existing width utilities.
3. Replace the old eyes/box/full-ID header and tip presentation. Inspect all callers and remove any newly orphaned header-only producer/catalog without adding dead-code allowances.
4. Verify lifecycle behavior via real session start, resume, model change, `/clear`, theme change, and terminal resize; review all affected snapshots.
5. Inspect `ui/profile.rs`, `ui/bench.rs`, and `benches/`. Update workloads affected by changed header dimensions/metadata. If no workload update is needed, record why; all targets must still compile.

### Phase E — Integrations and delivery files — **done 2026-09-10**

Harbor renamed to `harbor_pluto` / `PlutoAgent` / `LocalPlutoAgent` with no shim; `uv.lock` regenerated with a one-line diff and no dependency moved. Wire formats renamed (`pluto.events/v{1,2}`, `pluto_version`, `pluto.external-runner/v1`, `pluto.evaluation/v1`, `pluto_release`, `pluto.release/v1`), both schema documents renamed with their `$id`s. Release workflow, installer, xtask, eval scripts and every remaining doc swept. All four Harbor gates and the workspace suite green.

Every replacement used `visor` **not preceded by a letter**, which protects `advisory`, `supervisor` and `divisor` automatically; the handful of ours that are letter-preceded (`harbor_visor`, `LocalVisorAgent`) were renamed by explicit token rules.

### Phase E — original scope

1. Rename Harbor's distribution/module/classes and update wheel package declarations, mypy configuration, runners, imports and Docker build/binary paths. No import shim: grep the whole `integrations/harbor` tree for `harbor_visor` and fix every consumer in this step, because a missed one fails only when that code path is imported. Regenerate `uv.lock` without upgrading Harbor.
2. Update new event/stdout/stderr filenames and discovery globs together; retain old wire discriminators/keys. Exercise JSONL-to-ATIF conversion using production-emitted events.
3. Update installer and release workflow archive members, checksum paths, build metadata and upload/download artifact names as one set; each archive contains exactly one executable. Never publish during this phase.
4. Update current documentation and examples; preserve or label historical demonstrations, schemas and design studies. Update moved file links in the Python preview scripts and scoped instructions.

### Phase F — Review and handoff — **complete except the published-release gate**

Marked "done" on 2026-09-10, which overstated it: the rename, the audit, the staged install and every gate that runs on this machine are finished, but release packaging had been read rather than executed and the Docker-dependent Harbor gates had not run. As of 2026-09-11 both halves of `release.yml` have been executed end to end, the Docker gates have run, and the strict mock-model gate has **passed** on the approved `CAP_SYS_ADMIN` configuration. The only item still open is the published-release gate, which needs a real immutable artifact; nothing should be published to satisfy it. The outstanding items are listed at the end of this section.

**Exception table.** After the final audit, `visor` survives in exactly these places, all deliberate:

| Where | Count | Why it stays |
|---|---|---|
| `pluto-engine/src/tools/sandbox.rs` | 12 | Denies `~/.visor` so an upgraded user's old provider keys stay unreadable from a confined shell, plus the tests holding that denial in place |
| `pluto-cli/src/paths.rs` | 4 | The test proving the resolver never consults the legacy tree |
| `pluto-cli/src/runtime/headless.rs` | 1 | Comment stating a legacy `visor.db` in an explicit state directory is not opened |
| `docs/plans/PLUTO_RENAME_HANDOFF.md`, `docs/pluto-brand-ideas.md` | 73 | The two documents that describe the rename; Phase G must still find these names in history |

No file name contains `visor`. The `.git` hit is the worktree's gitdir pointer into `~/dev/visor/.git`, which is a directory name outside the repository, not tracked content.

**Staged install**, from `cargo install --path pluto-cli --root <tmp>` run outside the checkout against an isolated `HOME` seeded with a populated `~/.visor`: `pluto --version` reports `pluto 0.1.0`; only `pluto` and `mock-llm` are installed and no `visor` executable exists; the run created `~/.pluto/config.toml` and onboarded as a first run; the legacy tree was byte-identical afterwards and neither its `default_model` nor its credential reached the new config.

**Header captured from that installed binary** in a real 116-column terminal: the four wordmark rows are byte-identical to `header_ideas.py --design 2 --width 116`. A 56-column terminal falls back to the compact `PLUTO` line. The long absolute workspace path wraps under the metadata column without altering the lettering. Ember dark paints the wordmark `38;2;224;128;96` (`#E08060`) and Ember light `38;2;159;62;39` (`#9F3E27`) — the approved adjustment, not upstream's `#B84C30` — which also proves the embedded catalog resolves outside the checkout.

**Release packaging, executed 2026-09-10** using the workflow's own steps rather than by reading them. `cargo build --locked --release --target aarch64-apple-darwin -p pluto-cli --bin pluto` with `SOURCE_DATE_EPOCH=0`, then the workflow's `Package` block verbatim. Results: archive members are exactly `pluto`, `pluto-macos-arm64.sha256`, `pluto-macos-arm64-build-metadata.txt`, with no `visor` in any member name; `pluto-macos-arm64.tar.gz.sha256` verifies (`OK`) when checked from the directory it was recorded in — it stores a `dist/`-prefixed path, so it must be verified from the parent, not from inside `dist/`; the binary's own `.sha256` verifies after extraction into a clean directory; and the extracted binary, run from an unrelated directory against an isolated `HOME`, reports `pluto 0.1.0`, creates `~/.pluto`, and offers `ember-dark` as the default theme.

**Docker gates, executed 2026-09-10** after starting Docker Desktop (server 29.6.2). Running them surfaced three defects that no other gate can reach, because nothing else compiles the Dockerfile or the container's build context:

1. `builder.Dockerfile` copied only `repomap/`, `visor-engine/` and `visor-cli/` into the build context, while the workspace manifest has always also listed `visor-acp`, `visor-tui` and `xtask`. Cargo loads the whole workspace before building one package, so the build failed with `failed to load manifest for workspace member /workspace/pluto-acp`. **Pre-existing**: the same omission is present at `3305adb`, so this gate cannot have passed since those crates joined the workspace.
2. The same file built `--bin visor-cli` and installed `release/visor-cli`, but the binary target has always been named `visor`. Also **pre-existing**, and carried forward faithfully by the rename as `--bin pluto-cli`.
3. `themes/` was not in the build context. This one **is** new: Phase D compiles the bundled palettes in with `include_str!`, so the container build now needs that directory. The assets have since moved to `pluto-tui/themes/` and are copied with the crate.

All three are fixed in `builder.Dockerfile`, after which `build_local.py` produces a working `x86_64-unknown-linux-musl` binary.

#### The mock gate's tool-registry contract — resolved 2026-09-10

`server.py` pinned `REQUIRED_TOOLS = {"read_file", "write_file", "edit_file", "bash"}` and rejected any request whose set *differed*. The engine registers eight.

The contract is a **required subset**, and three independent readings agree:

1. The scenario scripts calls to exactly those four (`read-input`→`read_file`, `list-app`→`bash`, `create-`/`append-result`→`write_file`, `edit-result`→`edit_file`, `verify-result`→`bash`). It never calls the other four and has no stake in them.
2. The engine *does* support restricting a registry — `ToolFilter::All | Subset | None` in `agent/spec.rs` — but the gate configures none. `harbor_pluto.agent` invokes `pluto run` with no `--agent` flag, so the built-in `build` agent runs with `ToolFilter::All`. Nothing in the gate has ever arranged an exact set, so an exact assertion had nothing to hold it up.
3. The constant is named `REQUIRED_TOOLS` — "required" is a subset claim. The `!=` operator was the part that disagreed with its own name.

So the violating side was the assertion operator, not the engine. It now checks `REQUIRED_TOOLS - names` and names the missing tools instead of reporting a generic "unexpected tool registry". This is narrower than weakening: the check still fails when a tool the scenario drives is absent, which is the defect it exists for.

Coverage added in `tests/test_mock_openai.py`, all three verified to fail against a reintroduced defect:

- `test_a_registry_missing_a_scripted_tool_is_rejected_by_name` — drops each required tool in turn and expects rejection naming it. Fails when the check is removed.
- `test_a_registry_carrying_extra_tools_is_accepted` — pins the subset contract. **Fails against the original `!=`**, so this coverage would have caught the defect.
- `test_required_tools_match_the_scripted_calls` — derives the scripted tool names from the turns and asserts `REQUIRED_TOOLS` equals them, so adding a turn that calls a fifth tool cannot leave the constant behind.

Harbor suite is now 31 passed (was 28), with ruff and mypy clean.

#### What the gate now reaches, and the two drifts still blocking it

With the registry contract fixed the gate executes the **whole scenario**. Harbor's own verifier awards `reward = 1.0` and the trial records no exception: all six turns run, `write_file` creates and appends, `edit_file` applies its hunk, and `terminal` is reached.

`run_gate.py`'s *additional* validation, which is stricter than the task's verifier, still fails on two drifts that predate the rename and are unrelated to it:

1. **`read_file` argument drift — fixed 2026-09-10.** The mock sent `"line_count":1`; `ReadFileArgs` has no such field and is `deny_unknown_fields`, so the call was rejected with ``unknown field `line_count`, expected … `endLine`, `end_line` …``. The schema's `end_line` is one-based and inclusive, so `start_line:1, line_count:1` is `start_line:1, end_line:1`; both the server and the test fixture that mirrors it now send that. The call returns `status=ok` with `1: deterministic mock input` and the metadata footer.

   `run_gate.py` gained the assertion that was missing and that let this drift reach a reward-1.0 run: it now requires **every** tool result to be `status == "ok"`, naming any that are not, and requires the `read-input` result to contain the file's content. The pre-existing checks only compared *sets of tool names*, which a tool that ran and failed satisfies.

2. **No sandbox inside the task container.** Both `bash` calls escalate to host approval and headless denies them, so `verify-result` never runs. This is the only remaining blocker. See the proposal below.

Both are consequences of the engine growing a sandbox backend and changing a tool schema while this gate could not be run — it could not build at all until the Dockerfile fixes above.

#### The configuration is now written, opt-in, and still not applied — 2026-09-10

Prepared in `integrations/harbor/mock_openai/`, off by default and never
executed here:

| File | What it is |
|---|---|
| `sandbox/seccomp-base.json` | Docker's default profile, vendored verbatim from `moby/profiles@836ae4d3`, sha256 `536529b6…`, 13470 bytes |
| `sandbox/LICENSE.moby-profiles` | Apache-2.0, because vendoring the base is redistribution |
| `sandbox/PROVENANCE.json` | URL, commit, tag, digest and byte count of both files, and what the derivation changes |
| `task_sandbox.py` | The derivation, the validation, and what the lock records |
| `sandbox-compose.yaml` | The overlay: `build.dockerfile`, `cap_add: [SYS_ADMIN]`, `security_opt: [seccomp=${PLUTO_MOCK_OPENAI_SECCOMP:?…}]` on `main` |
| `tasks/tool-loop/environment/Dockerfile.sandbox` | The task image plus `bubblewrap`; the default `Dockerfile` beside it is untouched |
| `run_gate.py --task-sandbox` | The opt-in switch. Absent it the Harbor command and `gate-lock.json` are what they always were |

**Three gaps from the round-2 review, and what closed them.**

1. *The base was not pinned.* The first draft took the base file and its
   checksum as arguments, which pins nothing — any base plus its own digest
   satisfied that check, and a profile carrying an ungated `open_by_handle_at`
   passed both `derive` and `validate`. The base is now vendored with its
   upstream digest fixed in the repo, and `--task-sandbox` takes no profile at
   all: the only policy the gate can apply is the one derived here.
   `validate()` compares the whole document against that derivation, so an
   added, widened, removed or reordered rule anywhere is rejected — spot checks
   on `defaultAction` and the `pivot_root` entry are exactly what let the
   defect through.
2. *No `bwrap` in the image.* The task image installs only `ca-certificates`,
   so capabilities and a profile would have bought nothing: `bash` would keep
   escalating to host approval. `Dockerfile.sandbox` adds the one package and
   is selected through the overlay's `build.dockerfile`, which Compose resolves
   against the build context — pinned by Harbor to the task's `environment/`
   directory, which is where that file lives.
3. *The lock could not tell the two apart.* `scenario_hash()` covers the
   scenario, not the container's privileges, so a default run and one holding
   `CAP_SYS_ADMIN` recorded identical provenance. An opted-in run now writes a
   `task_sandbox` block: mode, base commit and digest, the applied profile's
   digest, and the digests of the overlay and the sandbox Dockerfile. A default
   run writes exactly the six fields it always did.

**Verified against the pinned APIs, from primary sources, not summaries:**

- Harbor at the pinned `97e65926…`: `--extra-docker-compose` is `list[Path]`,
  documented "Can be used multiple times", and
  `DockerEnvironment._docker_compose_paths` extends the compose list with them
  in the order given, after task-authored files. So the sandbox overlay is
  appended rather than replacing the scenario's own.
- Harbor sets no capabilities or security options on `main` — its only
  `cap_add` is `NET_ADMIN`/`NET_RAW` on its own egress sidecar — so nothing
  overrides or is overridden.
- Compose's `parseSecurityOpts` reads a `seccomp=<path>` profile from disk,
  compacts it and inlines the JSON, resolving the path through
  `project.RelativePath`. **The path must therefore be absolute**: relative
  resolution is against Harbor's project directory, not the overlay's. This is
  why the overlay takes the path from an environment variable the way the
  existing one takes its image and context.
- Docker Engine 29.6.2's `go.mod` requires `github.com/moby/profiles/seccomp
  v0.2.3`; that tag is commit `836ae4d37ef2ec995c77c99fc55f5b5f3af3a897`, and
  its `seccomp/default.json` has `defaultAction: SCMP_ACT_ERRNO` and **does not
  mention `pivot_root` anywhere** — which is exactly why the observed failure
  was `pivot_root: Operation not permitted`. The profile lives in `moby/profiles`
  now, not in `moby/moby`.

**One narrowing versus the original proposal.** The added rule is gated on the
capability, in the style of the profile's own `clone`/`unshare`/`mount` entry:

```json
{"names": ["pivot_root"], "action": "SCMP_ACT_ALLOW", "includes": {"caps": ["CAP_SYS_ADMIN"]}}
```

A container without `SYS_ADMIN` gains nothing from the profile alone, so the
two halves cannot drift apart into a profile that is broader than the
capability it was paired with.

**The profile diff, in full.** The derived profile is the vendored base with a
`_pluto` header naming its source, digest, license and modification — Apache-2.0
4(b) wants a modified file to say so in itself — and one rule appended to
`syscalls`:

```json
{"names": ["pivot_root"], "action": "SCMP_ACT_ALLOW", "includes": {"caps": ["CAP_SYS_ADMIN"]}}
```

`render()` emits upstream's own tab-indented formatting, and a test asserts the
vendored base round-trips through it byte-for-byte, so the derivation is
readable as that one-rule diff rather than as a whole-file reformat.

**Supported invocation** (nothing below has been run):

```sh
cd integrations/harbor
uv run python mock_openai/task_sandbox.py            # print the exact profile, no Docker
uv run python mock_openai/run_gate.py --local-binary artifacts/pluto --task-sandbox
```

The profile is derived, validated and digested into the jobs directory before
the first Docker call of any kind; a run that fails validation never reaches
`docker`. Cleanup is Harbor's existing teardown — `--keep-containers` still maps
to `--no-delete` and is the only thing that leaves a container behind. No daemon
setting changes and nothing is installed on the host.

**What is unchanged, and the one thing that is not.** A default run produces the
same Harbor command and the same six `gate-lock.json` fields as before — the
overlay and the profile are outside `scenario_hash()`, which digests the sidecar
`Dockerfile`, `server.py`, `docker-compose.yaml` and the task tree.
`Dockerfile.sandbox`, however, *is* in the task tree, so `scenario_hash()` — and
with it the sidecar image name and the `scenario_sha256` field — changes once,
for both modes. That is a cache and content identity moving because the task
directory's contents really did change; no default behaviour moves with it.

**Known gaps — this is not ready to call done.**

- **It has never been run.** The control matrix below was produced against a
  throwaway `ubuntu:24.04` + `bubblewrap` image, not against this task image
  under Harbor. That the three controls together let the engine's bubblewrap
  backend activate, confine `bash`, and satisfy both halves of the credential
  check is the thing the run has to establish; nothing here establishes it.
- Adding `Dockerfile.sandbox` to `environment/` changes
  `environment_content_hash`, and it is inside the task tree that
  `scenario_hash()` digests, so both identities move once, for both modes.
  Cache and content identity, not behaviour.

**A shared-image-tag gap was claimed here in round 2 and is withdrawn.** It
said the default and bubblewrap images would collide on one
`hb__<environment_content_hash>` tag, because that hash covers `environment/`
and not `build.dockerfile`. The hash claim is right; the conclusion did not
follow, because **that name is never applied to any image on the build path**.
Traced through the installed Harbor, which `direct_url.json`, `uv.lock`,
`pyproject.toml` and `HARBOR_COMMIT` all agree is the pinned
`97e65926…`:

- `main_image_name` has exactly three occurrences: the `ComposeInfraEnvVars`
  field, the `_main_image_name` property, and `_validate_image_os`. Nothing
  else reads it.
- No compose file interpolates `${MAIN_IMAGE_NAME}`. `docker-compose-build.yaml`
  carries `build.context`, `pull_policy` and `command` and no `image` key, and
  none of the three generated overlays — `write_env_compose_file`,
  `write_mounts_compose_file`, `write_resources_compose_file` — sets one
  either; they write `environment`, `volumes` and resource fields under
  `services.main`. The only `image` keys in the package are
  `docker-compose-prebuilt.yaml`'s `${PREBUILT_IMAGE_NAME}`, which this task
  never takes because it declares no `docker_image`, and a mount field in
  `self_bind_mount`.
- So Compose tags the built image from the **project name**, which is
  `_sanitize_docker_compose_project_name(session_id)` — per trial. Two runs in
  different modes cannot share it.
- `_validate_image_os` therefore inspects a name that does not exist on the
  build path, and its own failure branch logs "Skipping image OS validation …
  docker inspect returned <non-zero>" and returns. An unused env value and a
  lookup that no-ops were the whole basis of the claim.

No image workaround is needed and none has been added.
- ~~**The running daemon's version was not re-verified.**~~ **Closed
  2026-09-11.** `docker version --format '{{.Server.Version}}'` reports
  **29.6.2**, the engine the base is pinned to. The pin stands as written.

#### Why these controls — the evidence the proposal rests on

The namespace error alone did not establish what is required, so each control was tested separately against a throwaway `ubuntu:24.04` + `bubblewrap` image running `bwrap --ro-bind / / --dev /dev --die-with-parent`. That image is **not** the task image, which is why "install bubblewrap" is a third control rather than an assumption:

| Configuration | Result |
|---|---|
| Docker defaults | `Creating new namespace failed: Operation not permitted` |
| `--security-opt seccomp=unconfined` alone | `Creating new namespace failed` |
| `--security-opt apparmor=unconfined` alone | `Creating new namespace failed` |
| `--cap-add SYS_ADMIN` alone | gets further — fails at `pivot_root: Operation not permitted` |
| **`--cap-add SYS_ADMIN` + default seccomp profile with `pivot_root` allowed** | **works** |
| `--cap-add SYS_ADMIN` + `seccomp=unconfined` | works |
| `--privileged` | works |

Docker's seccomp documentation explains the split exactly: `clone` and `unshare` "Deny cloning new namespaces. Also gated by `CAP_SYS_ADMIN` … except `CLONE_NEWUSER`", while `pivot_root` is denied outright as a "privileged operation" with no capability carve-out. That is why the capability alone advances the failure from namespace creation to `pivot_root`, and why relaxing seccomp alone changes nothing. The kernel is not the obstacle: `/proc/sys/user/max_user_namespaces` is 31735 and this LinuxKit 6.12 kernel has no `unprivileged_userns_clone` knob.

**Minimum change, for approval** — as implemented above, with the `pivot_root`
allow itself gated on the capability and the package the earlier experiment got
for free made explicit:

```
build.dockerfile = Dockerfile.sandbox          # the task image + bubblewrap
--cap-add SYS_ADMIN
--security-opt seccomp=<moby/profiles@836ae4d3 seccomp/default.json
                        + {"names":["pivot_root"],"action":"SCMP_ACT_ALLOW",
                           "includes":{"caps":["CAP_SYS_ADMIN"]}}>
```

**Security impact.** `CAP_SYS_ADMIN` is the broadest capability Linux has — mount, `setns`, and much else — so a compromised task container gains substantially more than the default. Allowing `pivot_root` on top of the default profile is comparatively narrow. This is still materially less than `--privileged`, which additionally grants every other capability, exposes host devices, and disables AppArmor and the seccomp profile wholesale. Note the exposure is bounded by what the container already is: a disposable, network-restricted task environment holding a mock credential, not a production host.

**Alternatives, in order of decreasing confinement:**

1. The three controls above.
2. Run the scenario with `--yolo` so host execution is auto-approved. **Not recommended:** it makes `bash` run unconfined, so the run would no longer demonstrate the confinement the credential check exists to prove.
3. Accept that this scenario cannot verify credential isolation in-container, and cover it only by the macOS Seatbelt tests in `pluto-engine`. This loses the Linux side entirely, which is the platform that ships.

**Withdrawn: the no-op external runner.** An earlier draft recommended
configuring `SandboxBackend::External` with a runner that does nothing inside
the already-isolated container, on the grounds that it needs no capability
change. It cannot work as evidence, and it is dropped rather than deferred: the
property under test is that a confined `bash` cannot read Pluto's credentials
*while running in the same container as Pluto*. A runner that confines nothing
leaves `~/.pluto/credentials.toml` and `MOCK_OPENAI_API_KEY` exactly as readable
as any other file there, so `credential-unavailable` would be reporting the
container's contents rather than any isolation the engine performed. It would
turn the gate green while proving strictly less than the denied `bash` calls do
today.

**The strict credential check is preserved and strengthened either way.** `run_gate.py` now requires *both* halves of the scripted verification command in the same run: `result-ok`, proving the sandboxed Bash could read the workspace file the scenario wrote, and `credential-unavailable`, proving `MOCK_OPENAI_API_KEY` was absent from its environment. The control matters — `credential-unavailable` on its own is equally satisfied by a Bash that never ran, which is precisely the state the gate is in today.

#### Reward is not gate success

Worth separating, because they have disagreed at every step: Harbor's verifier awarded `reward = 1.0` on runs where two tool calls **errored** — the `line_count` rejection, and both denied `bash` calls. The task's own `test.sh` checks the workspace end state, which the `write_file`/`edit_file` chain reaches regardless. Only the strict gate inspects the event log for what actually happened. Treat `reward = 1.0` as "the files ended up right", not "the agent did the work".

What the run does prove: the renamed binary builds for musl, installs into the container, launches under Harbor, completes the scripted tool loop, emits `pluto.events/v2` records carrying `pluto_version` into `agent/pluto-events.jsonl`, keeps state in `agent/state/pluto.db`, and satisfies the task verifier.

**Still pending — Phase F is not complete.** It closes only when these pass, or when the user approves a scoped exception in writing:

- [x] **The strict mock-model gate — PASSED 2026-09-11**, on the approved
  configuration and nothing broader. See "The gate run" below. The paragraph
  that follows is the pre-run statement of what was outstanding, kept because it
  is what the run was judged against.
- [ ] ~~**The strict mock-model gate.**~~ One blocker remained: both `bash` calls are denied because the task container has neither a usable sandbox nor a `bwrap` binary. The configuration is written, opt-in, pinned and statically tested, but **it has never been executed**, and what the tests establish is only that the intended policy is the one that would be applied — the profile is the pinned base plus one capability-gated rule, the overlay selects the bubblewrap image, and validation completes before any Docker call. None of that is evidence that `bash` is actually confined: that requires one approved run of `uv run python mock_openai/run_gate.py --local-binary artifacts/pluto --task-sandbox`, which launches a container holding `CAP_SYS_ADMIN`. It passes only if the engine's bubblewrap backend activates and the same command reports **both** `result-ok` and `credential-unavailable`. Everything else in the gate passes: the registry contract, the `read_file` call, all six turns, the token accounting.

  Two preconditions, both established 2026-09-11 and neither of them approval:
  **(a)** `artifacts/pluto` must be rebuilt first — the committed one is three
  commits stale and predates the uncommitted work, so a run today would gate a
  binary nobody is reviewing; **(b)** the configuration itself is pre-flighted.
  Derivation, validation and digesting all succeed without touching Docker; the
  derived profile is `4246c717…`; `harbor` resolves in the venv; and the command
  the gate would execute places `sandbox-compose.yaml` **after** the scenario's
  own `docker-compose.yaml`, which is the order Harbor merges in. What remains
  is solely the privileged run.
- [ ] **The published-release Harbor gate — still deferred, 2026-09-11.** It needs a real immutable artifact and hash. Nothing has been released, and **nothing should be published to satisfy a local gate**. This is the only gate left open after Phase G completed, and it stays open by choice: cutting a release to turn a checkbox green would invert the point of the gate, which is to verify a release that exists for its own reasons. It unblocks itself the first time a Pluto release is cut for real.
- [x] **Linux packaging — executed 2026-09-11.** See the round-4 section below.

#### The gate run — 2026-09-11, approved, passed

Approved by the user on 2026-09-11 for exactly the reviewed configuration:
`cap_add: [SYS_ADMIN]` plus the pinned base with the one capability-gated
`pivot_root` rule. No `--privileged`, no `--yolo`, no other permission change,
and none was needed.

```sh
cd integrations/harbor
uv run python mock_openai/run_gate.py \
  --local-binary ~/dev/pluto-artifacts/2026-09-11/pluto --task-sandbox
```

**The confinement is real.** All six tool results report `status = ok`,
including **both** `bash` calls — the two that had escalated to host approval
and been denied on every previous run. The scripted verification command emitted
**`result-ok credential-unavailable`** in the same run: `result-ok` proves the
sandboxed Bash could read the workspace file the scenario wrote, and
`credential-unavailable` proves `MOCK_OPENAI_API_KEY` was absent from its
environment. `terminal` is `completed`; every record carries `pluto.events/v2`.
Harbor reported reward 1.0 with no exception, and its teardown left no
container behind.

`gate-lock.json` for the run:

| Field | Value |
|---|---|
| `binary_sha256` | `b216f992…` |
| `source_commit` | `427a52604b59034f325d57dedad1ba71046e2245-dirty` |
| `sidecar_image_digest` | `sha256:ed253fd2…` |
| `scenario_sha256` | `fef84bf48ec4dc8a…` |
| `task_sandbox.applied_profile_sha256` | `4246c717…` |
| `task_sandbox.base_commit` / `base_sha256` | `836ae4d3…` / `536529b6…` |
| `task_sandbox.added_capabilities` | `["SYS_ADMIN"]` |
| `task_sandbox.allowed_syscalls` | `["pivot_root"]` |

The `-dirty` suffix is the new provenance marker doing its job: the binary was
built from this working tree, which carries uncommitted work.

**The binary.** Built fresh into `~/dev/pluto-artifacts/2026-09-11/` — a
separate directory, as instructed. `integrations/harbor/artifacts/` is untouched
and still holds the 2026-09-10 binary (`33f4e773…`, `9833640`) for comparison.

**The first attempt failed, and the failure was the gate's own.** Harbor had
already reported reward 1.0 and every tool result had already succeeded when
`validate_output` aborted with `expected one Harbor result, found 2`. It
`rglob`bed the whole `--jobs-dir`, which Harbor fills with **one timestamped
directory per run** and never prunes — so the gate could only ever pass on a
jobs directory that had never been used, and the 2026-09-10 run masked it by
being the first. Not a sandbox failure and not a reason to broaden anything:
`main()` now records the run directories before the Harbor call and validates
the one that appeared, failing loudly if that is not exactly one. The
credential-leak scan still covers `gate-lock.json` and the derived profile,
which sit beside the run directory, via an explicit `also_scan` argument rather
than by sweeping an earlier run's artifacts and reporting them as this run's.

Covered by `test_a_second_run_validates_its_own_run_directory_not_the_whole_jobs_dir`,
which drives `run_gate.py` end to end against a jobs directory that already
holds a stale run, with stand-ins for `docker` and `harbor` on `PATH`. It
asserts the failure is about *this* run's artifacts rather than about counting,
and it **fails with `found 2`** against the reintroduced defect. The gate was
then re-run at the same permissions and passed.

#### Round 4 — 2026-09-11

**Independent verification of the pinned base.** The vendored
`sandbox/seccomp-base.json` was fetched from its recorded upstream URL and is
**byte-identical**: `sha256 536529b6…`, 13470 bytes, matching `PROVENANCE.json`
and `BASE_SHA256`. Until now the pin was only self-consistent — the file, the
provenance document and the constant agreed with each other, which any tampered
triple also does. `pivot_root` appears **zero** times in that base, so the added
rule grants a syscall the base denies rather than widening one it already
allows, and `render()` round-trips the base byte-for-byte. The running daemon is
Docker Engine **29.6.2**, the version the base is pinned for.

**Linux release packaging, executed end to end.** `release.yml`'s
`linux-x86_64` `Package` block was run **verbatim** inside an ordinary
`ubuntu:24.04` container — default seccomp, no `cap_add`, no `--privileged` —
against the `x86_64-unknown-linux-musl` binary produced by `build_local.py`.
This is the half that had only ever been exercised indirectly. Two
substitutions, both stated rather than hidden: `rustc`/`cargo` are not in that
image, so the two version lines were supplied from the build's own
`build-metadata.txt`; and `GITHUB_REF_NAME`/`GITHUB_SHA` were set by hand, as
the workflow reads them from the Actions environment.

| Check | Result |
|---|---|
| Archive members | exactly `pluto`, `pluto-linux-x86_64.sha256`, `pluto-linux-x86_64-build-metadata.txt` |
| Member names contain `visor` | none |
| Reproducibility fields | every member `0/0`, mode `0555` on `pluto`, mtime `1970-01-01` — `--sort=name --mtime --owner=0 --group=0 --numeric-owner` all took effect |
| `pluto-linux-x86_64.tar.gz.sha256` | `OK` from the parent of `dist/`; **fails from inside `dist/`**, because it records a `dist/`-prefixed path — same trap as the macOS half |
| Binary `.sha256` after extraction | `OK` |
| Extracted binary vs built binary | byte-identical (`cmp`) |
| Linkage | `statically linked` |
| `pluto --version`, run from an unrelated directory with `env -i HOME=/isolated` | `pluto 0.1.0` |
| State root on `--version` | **none created** — `--version` prints and exits without touching state. The macOS note that the extracted binary "creates `~/.pluto`" came from a different invocation; `--version` alone does not, and should not. |
| `pluto --sessions` on an empty isolated `HOME` | `no sessions recorded yet`; creates `~/.pluto/{config.toml,pluto.db}` and `~/.local/share/pluto`, and **no** `~/.visor` |
| Generated `config.toml` | `# name = "ember-dark"  # built-in theme name; this is the default` |
| `grep -ri visor` over the generated state | no matches |

**Re-run 2026-09-11 against the binary that actually matters.** The table above
was produced against `acea43ec…`, a binary built before the theme fix landed and
now superseded. Packaging evidence against a binary nobody ships is not
packaging evidence, so the whole block was re-executed verbatim against
**`b216f992…`** — the same binary the strict Harbor gate passed with. Every row
reproduces: members exactly `pluto` + the two metadata files, all `0/0`, `0555`,
mtime `1970-01-01`, no `visor` in any member name; `dist/pluto-linux-x86_64.tar.gz: OK`
from the parent and failing from inside `dist/`; `pluto: OK` after extraction;
`cmp` byte-identical; `statically linked`; `pluto 0.1.0` from an unrelated
directory under `env -i`; `pluto --sessions` creating
`~/.pluto/{config.toml,pluto.db}` and `~/.local/share/pluto` with no `~/.visor`;
`ember-dark` named as the default in the generated config; and no `visor`
anywhere in the generated state. Archive digest `e9e4eb04…`.

**Linux packaging is therefore closed, and closed against the shipped
artifact** — not against a musl build and not by inference from the Harbor pass.
The two are separate claims and both now hold for `b216f992…`.

**Musl build versus packaging validation — they are different claims.** The
Harbor container build produces a musl binary and proves the Dockerfile
compiles; it says nothing about archive membership, checksum paths, extraction,
or execution with isolated state. The table above is the second claim, and it is
the one that was outstanding. The musl *toolchain* is still not on this host —
no `x86_64-unknown-linux-musl` target and no musl linker — so the compile
happened in `build_local.py`'s pinned `rust:alpine` container, not natively.

**The artifact the strict gate would use is stale.** `integrations/harbor/artifacts/`
still holds the 2026-09-10 build: `build.json` records `98336409…` (`9833640`),
three commits behind `HEAD` (`427a526`), and predating every uncommitted change
in this tree. A run today would pin `binary_sha256 33f4e773…` and record a
`source_commit` that does not contain what is being gated. A freshly built
binary from the current tree hashes `acea43ec…` — a different binary. **Rebuild
before the strict gate runs.** Nothing in `artifacts/` was overwritten here; the
rebuild went to a scratch directory so the existing artifact is preserved for
comparison.

**Defect found and fixed: `build_local.py` attributed a dirty-tree build to
`HEAD`.** The Docker build context is the *working tree*, so uncommitted changes
are compiled in while `git rev-parse HEAD` still names a commit that does not
contain them — and `run_gate.py` copies that string into `gate-lock.json` as the
run's provenance. `source_commit()` now appends `-dirty` when
`git status --porcelain` is non-empty. `source_commit` is a free-form string in
`BinarySelection`, so the suffix flows into the lock without any other change.
Covered by `test_a_build_from_an_uncommitted_tree_is_not_attributed_to_head`,
parametrized over a modified tracked file and an untracked one, and verified to
fail against the reintroduced defect.

**Defect found and fixed: the fallback notice named a theme that had not
loaded.** When *every* candidate failed and the session fell through to
`Theme::dark()`, `ThemeFallback` was constructed with the last candidate —
`kanagawa-wave` — so the banner read `using kanagawa-wave.` about the very theme
that had just failed. The bookkeeping behind it was also dead: the `applied =
candidate` assignment in the loop's error arm can never change the outcome,
because the last candidate is always `FALLBACK_THEME`, which is what `applied`
was initialised to. Dropping that assignment passed all twelve unit tests and
the tmux case, which is how the defect was found rather than guessed.

`ThemeFallback::applied` is now a typed `AppliedTheme` — `Resolved(ThemeSelection)`
or `BuiltIn` — rather than a `ThemeSelection` that had no way to spell "the
framework's asset-free theme". `describe` matches it exhaustively and the
exhausted path reports `the built-in dark theme`. The `ThemeSelection` returned
to the rest of the session stays `kanagawa-wave`, unchanged: it is the slug the
picker and the status line read, `Theme::dark()` has no catalog entry to name,
and the notice — not that value — is what tells the user which palette painted
the screen.

Mutation evidence for the new guard, both drawn from the code rather than from a
list of known failures:

| Mutation | Caught by |
|---|---|
| `applied = candidate` dropped from the loop's error arm | **nothing** — 12 unit tests and the tmux case all stayed green. This is the defect, not a test gap: the assignment was unreachable in effect. |
| The exhausted path reports `Resolved(kanagawa-wave)` instead of `BuiltIn` | 2 unit tests |
| `*slug == default_name` inverted to `!=` in `failed_default` | 1 unit test |
| `state.note_session(&fallback.notice())` replaced by a discarded call | **tmux only** — all 12 unit tests stayed green, re-confirming the terminal case is not redundant |

**Defect found and fixed: `evaluation/run_funnel.py` failed `mypy --strict`.**
Pre-existing, untouched by the rename work, and a standing failure of the Harbor
gate: `json.loads` returns `Any`, so `load_manifest` returned `Any` from a
function declared `dict[str, Any]`. A manifest that is a list or a bare string
also reached `.get` as an `AttributeError` rather than as the validation failure
every other malformed manifest gets. Both are closed by narrowing the loaded
value before the `schema_version` check.

**Gates executed 2026-09-11, after the changes above.** `cargo test --workspace
--locked`: **1504 passed / 0 failed / 2 ignored**. `cargo fmt --check`,
`cargo clippy --workspace --all-targets -- -D warnings`,
`cargo clippy -p pluto-cli --all-targets --features bench -- -D warnings`,
`cargo check -p pluto-cli --all-targets --features bench`,
`cargo clippy -p pluto-tui --all-targets -- -D warnings`: clean.
`cargo test -p pluto-tui --all-features --all-targets`: 92 passed. The
`pluto-tui` boundary scan: clean. `mock_headless`: 15 passed. `tmux_interrupts`:
18 passed. `tmux_resize_reflow`: 4 passed.
`PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants --locked`:
1 passed in **13.27 s**. Harbor: **51 passed** (was 49), `ruff check`,
`ruff format --check` and `mypy` all clean.

### Phase F — original scope

1. Run all applicable gates below. Review remaining `visor` occurrences against the exception list; zero grep matches is not the goal.
2. Verify a staged install outside the checkout with isolated state; inspect archive listings/checksums and run the installed `pluto`.
3. Capture the actual 116-column Ember dark header and narrow/light variants. Compare them directly to the locked preview; do not accept goldens blindly.
4. Report implementation, upgrade behavior, test evidence, exact failures/skipped gates, residual legacy names and external release tasks. The release notes must say in plain words that this version does not read `~/.visor` and that users re-onboard. Use scoped conventional commits with concise durable-context bullets. Move this plan to `done/` only when implementation is shipped.

### Phase F½ — Integration — **executed 2026-09-11 on `integration/pluto-rename-and-security`**

Both merges are done and every gate is green on the result. **`master` has not
been moved**: it is still `ac58823`. The work sits on
`integration/pluto-rename-and-security`, ready to fast-forward.

**Why not on `master` directly.** The target checkout `~/dev/visor` was
**occupied** — a running `pluto`/`visor` process (pid 53936), a `tmux` server and
a shell all held a working directory inside it, and `master` is the branch
checked out there. Per the instruction to prepare the integration in an isolated
checkout when the target is busy, a new worktree was created at
`~/dev/worktrees/pluto-integration`. This is also the first hard evidence for
Phase G's session-quiescence precondition: something is live in that checkout.

To land it, in the main checkout once it is idle:

```sh
git -C ~/dev/visor merge --ff-only integration/pluto-rename-and-security
```

#### The commits

| Commit | What |
|---|---|
| `07f27d1` | `merge(rename): integrate the Pluto rename and its follow-up fixes` |
| `39478d7` | `merge(security): integrate the release-readiness review onto the rename` |
| `b8d2430` | `fix(cli): clear two lints the integration surfaced` |
| `6532812` | `test(tmux): report the pane when the task-panel exit status is wrong` |

#### Step 1 — the rename, 3 conflicts, as priced

All three against master's `ac588232f`, all in the theme startup path, all
resolved to this branch's side: `Option<ThemeFallback>` over `Option<String>`,
the default-first candidate chain over master's flat `kanagawa-wave`, and
`AppliedTheme::BuiltIn` for the exhausted case that master reported as
`using kanagawa-wave` — the theme that had just failed.

One thing was carried over from master rather than dropped: its tmux case used
a **missing** `--theme-file`, which fails in resolution with `ThemeError::Io`,
where this branch's case uses an unparseable file and fails in the parser with
`Parse`. Both are now cases in
`an_unusable_startup_theme_warns_and_leaves_the_session_usable`, which is why
`tmux_interrupts` is 19 tests rather than 18.

#### Step 2 — the security review, 25 conflicts, as priced

Taken, renamed: the sandbox write-narrowing; `persist`, `log_capture`,
`toml_diagnostic`, `sanitize`; log rotation with a 7-day cap and
`DEFAULT_LOG_FILTER` at `info` rather than `debug`; owner-only config creation;
`record_cli_state`; the bash runner request moved under the deadline and cleanup
guard.

Dropped, deliberately: `legacy_workspace_config`, `import_workspace_config`,
`config_is_pristine_default`, `pluto config migrate`, and
`tests/{config_migrate,relative_config_paths}.rs`.

**Three resolutions that the conflict list did not surface, and that a
count-based review would have shipped broken.**

1. **`sandbox.rs` auto-merged into code that would not compile, and whose
   *intent* was worse than the compile error.** It was never reported as a
   conflict. The incoming deny-write block named their single `visor_home`,
   while this tree passes `state_roots: &[PathBuf]`. Had the variable happened
   to exist, the result would have denied writes to one root and silently left
   the legacy root writable. It now iterates every root: a credential that
   cannot be *read* can still be truncated or replaced.
2. **`ensure_config_file` won the auto-merge in its pre-hardening form**, so
   the config was created with the umask's mode. Nothing in the conflict list
   said so; `an_installation_is_private_under_a_permissive_umask` caught it,
   failing with `left: 438 right: 384` — `0o666` where `0o600` was required.
   The incoming version is now in place, and `StateLayout::ensure_root` routes
   through `create_private_dir`, so all three entry points — interactive,
   headless and ACP — get the mode right in one place.
3. **A leftover `report_legacy_workspace_config` call survived in `acp.rs` and
   `headless.rs`** after the migration was dropped, because those call sites
   merged cleanly. Removed with the function.

**Verified as behaviour, not as a merge result.** From the shipped musl binary,
in a container, against an isolated `HOME`: `~/.pluto` is `700` and
`~/.pluto/config.toml` is `600`. That is the hardening actually taking effect,
not merely compiling.

**`R06` kept, adapted.** `a_repository_config_file_does_not_become_global_configuration`
plants **both** `visor.toml` and `pluto.toml` and asserts neither reaches global
config nor grants `auto_approve`. Pluto reads no workspace-local config, so the
property holds by construction — which is precisely why the test earns its
place: nothing would fail today if someone added such a reader tomorrow.

**Three `mutation-*` goldens moved.** A raw tab in tool output now expands to
spaces. That is `sanitize` doing what it was added for, confirmed against
`TAB_INDENT` in `pluto-tui/src/sanitize.rs` rather than accepted blind.

**The preserve list is intact**, re-counted after the rename sweep:
`sandbox.rs` 13 (12 + one new assertion from the review), `paths.rs` 4,
`headless.rs` 1. Every load-bearing literal is verbatim, including
`vec![home.join(".pluto"), home.join(".visor")]` and
`root.ends_with(".visor")`. The sweep used the identifier-aware rule — `visor`
not preceded by a letter — and excluded those three files and the two rename
documents. It initially rewrote the two rename documents, which was caught and
reverted; that is exactly the failure mode the Phase G preserve list warns about,
observed here at small scale.

#### Gates on the integrated tree

| Gate | Result |
|---|---|
| `cargo test --workspace --locked` | **1591 passed / 0 failed / 2 ignored** (1504 + 87) |
| `cargo fmt --check` | clean |
| `cargo clippy --workspace --all-targets --features pluto-cli/bench -- -D warnings` | clean |
| `cargo clippy -p pluto-tui --all-targets -- -D warnings` | clean |
| `cargo check -p pluto-cli --all-targets --features bench` | clean |
| `cargo test -p pluto-tui --all-features --all-targets` | 111 passed |
| `pluto-tui` boundary scan | clean |
| `mock_headless` | 17 passed |
| `tmux_interrupts` / `resize_reflow` / `task_panel` / `plan_handoff` | 19 / 4 / 1 / 2 passed |
| `PROPTEST_CASES=1024 … repaint_invariants` | 1 passed, 16.23 s |
| Harbor: pytest / ruff / ruff format / mypy | 52 passed; all clean |
| **Strict Harbor gate, `--task-sandbox`** | **passed** |
| Linux release packaging | passed |

**The strict gate on the integrated tree.** Binary `132acfaf…`, built from the
integrated tree with clean provenance — `source_commit 6532812…`, no `-dirty`.
All six tool results `ok`, both `bash` calls confined, `result-ok` and
`credential-unavailable` from the same command, `terminal: completed`. Same
pinned profile `4246c717…`, same `SYS_ADMIN` + `pivot_root`, nothing broadened.
A reproducibility datum fell out of it: rebuilding after a test-only commit
produced a byte-identical binary.

**Linux packaging, refreshed against `132acfaf…`.** Members exactly `pluto` plus
the two metadata files, `0/0`, `0555`, mtime `1970-01-01`, no `visor` in any
name; archive checksum `OK` from the parent of `dist/` and failing from inside
it; `pluto: OK` after extraction; `cmp` byte-identical; statically linked;
`pluto 0.1.0` and a correct first-run state root from an unrelated directory.

#### The tmux failure — still unresolved

An intermittent failure of `tmux_task_panel` was seen **once**, on 2026-09-11,
during a full-workspace run: 771 passed / 1 failed. It has not recurred in
**six** subsequent full-workspace runs (three before the integration, three
after) or in ten isolated runs of that target. No diagnostics were captured,
so there is no evidence for any explanation, and an earlier note here calling it
load-sensitive and unrelated to the changes was **withdrawn — that was a guess,
not a finding**.

What was done instead of explaining it: the one assertion in that test carrying
no diagnostics now carries them. `wait_for_exit`'s timeout branch already
reports the pane, but a *non-zero exit* printed only the two integers, which is
why the failure could not be diagnosed. The assertion is unchanged; only its
failure message is. The test was not weakened, and the failure remains open.

### Phase F½ — the plan, as priced before execution

Every number below comes from `git merge-tree --write-tree`, which computes a
merge and writes no ref and no commit. Nothing has been merged, rebased or
pushed, and `master` is untouched.

#### The merge order, and what it costs

| Step | Merge | Conflicts |
|---|---|---|
| 1 | `feat/header_redesign` (rename + follow-ups) → `master` | **3** |
| 2 | `review_overall` → `master` | **25** |
| — | *total* | **28** |

The inverted order was rehearsed too, because `review_overall` merges into
today's `master` with **zero** conflicts and that looks like a free lunch:

| Step | Merge | Conflicts |
|---|---|---|
| 1 | `review_overall` → `master` | 0 |
| 2 | `feat/header_redesign` → that result | 27 |
| — | *total* | **27** |

It is not a free lunch: the rename has to be applied to `review_overall`'s 77
files either way, and the cost simply moves from step 2 to step 2. One conflict
apart, the orders are equivalent, so **the requested order stands** — rename
first. It also has the better failure mode: step 1 is three conflicts in files
this branch already owns, so `master` is renamed and green before anything
larger is attempted.

Step 1's three conflicts are the known ones, and the handoff already records the
decision: `bootstrap.rs`, `event_loop.rs` and `tmux_interrupts.rs`, all against
master's `ac588232f`. Master's *policy* was already adopted on this branch;
what conflicts is the return type. **This branch's side wins**, since master's
diff is against `visor-cli` paths that no longer exist.

#### `review_overall` — the resolutions, from the diffs rather than the log

Commit count and added tests are not evidence. These are the changes that
matter, read.

**Take, after renaming the paths:**

| Change | Why it survives the rename |
|---|---|
| `sandbox.rs` write-narrowing — `.cargo` → `.cargo/{registry,git,.package-cache}`, `.npm` → `_cacache`/`_logs`, `.gradle` → four caches, `.m2` → `repository`, `.rustup` dropped entirely | The real finding: `~/.cargo` was writable as a whole, so `~/.cargo/bin/cargo` was replaceable and a planted binary there runs under the **next ordinary host command**, outside any sandbox. Denying credential *reads* did nothing about it. Orthogonal to the rename. |
| `pluto-engine/src/persist.rs` (new) — one private-file/directory policy | Applies to `~/.pluto` verbatim. New file; no conflict beyond its location. |
| `log_capture.rs` (new) + the default log no longer keeping a copy of the conversation | Rename `VISOR_LOG_PAYLOADS` → `PLUTO_LOG_PAYLOADS`, per section 4. |
| `toml_diagnostic.rs` (new) — credential document kept out of parse diagnostics | Straight adoption. |
| `pluto-tui/src/sanitize.rs` (new) + control-sequence stripping | Straight adoption. |
| Provider byte limits; stream error / premature EOF no longer read as a finished turn; wire types out of the default public API; credential exclusions published with the registry | Straight adoption. |
| Workspace root made private and fallible; reads bounded by the configured limit; bash under the deadline and cleanup guard; supervised mutation workers | Straight adoption. |
| Unloadable discovered agent reported instead of discarding the rest; CRLF agent offsets; declared Rust version; full gate on both systems | Straight adoption. |

**Do not take:**

| Change | Why |
|---|---|
| `migrate_workspace_config` → `legacy_workspace_config` / `import_workspace_config` / `config_is_pristine_default`, and the `visor config migrate` command | This is the **whole** of `review_overall`'s `paths.rs` diff. It converts an automatic legacy import into an explicit command. Pluto imports nothing — section 4's clean break — so there is no legacy import to make explicit. |
| `visor-cli/tests/config_migrate.rs` | Tests the command above. |
| `visor-cli/tests/relative_config_paths.rs` | Depends on the same `visor_home()`-era resolver. Re-derive against `StateLayout` if the property is still wanted. |

The vulnerability behind `c720099` — a cloned repository planting a
`visor.toml` that first launch imports, setting the user's approval policy,
sandbox and provider endpoints for every later session — **is already absent
here, by construction**: `grep` finds no `migrate_workspace_config` and no
workspace-local config import of any name in the current tree. Take the
finding's absence, not its mechanism. If a workspace-local `pluto.toml` is ever
introduced, this is the failure mode it must not reproduce.

**The two resolutions that must not be done by accepting a side wholesale:**

1. **`visor-cli/src/paths.rs` — reported as modify/delete.** The rename moved
   the file; `review_overall` modified it; git leaves `review_overall`'s version
   at the old path. Accepting it reinstates `visor-cli/src/paths.rs` as a second,
   stale resolver beside `pluto-cli/src/paths.rs`. **Resolution: delete the old
   path, keep `pluto-cli/src/paths.rs` exactly as it is.** Its four preserve-list
   entries and the test proving the resolver never consults `~/.visor` are
   unchanged by this merge.
2. **`sandbox.rs` — the signatures differ.** `review_overall` has
   `seatbelt_profile(workspace, home, visor_home: &Path)` — **one** state root.
   This branch has `roots: &[PathBuf]`, holding `~/.pluto` *and* `~/.visor`,
   which is the legacy credential denial. **Resolution: keep this branch's
   two-root signature and `protected_state_roots`, and apply `review_overall`'s
   new deny-write `(subpath …)` line to *both* roots.** Taking their side
   collapses the denial to one root and removes the protection; the test that
   guards it asserts `root.ends_with(".visor")` and would be removed with it.

**Eight file-location conflicts.** Every new file lands under `visor-*/` and
must be relocated: `pluto-engine/src/{persist,log_capture,toml_diagnostic}.rs`,
`pluto-tui/src/sanitize.rs`, `pluto-engine/tests/fs_allocation_limits.rs`, and
the two `pluto-cli/tests/` files above (which are dropped, not moved).

**Remaining content conflicts**, all ordinary: `bootstrap.rs`, `headless.rs`,
`config.rs`, `config/provider_section.rs`, `runtime/{acp,config,effects,session}.rs`,
`tools/bash.rs`, `tests/support/mock_llm.rs`, `xtask/src/main.rs`, `Cargo.lock`,
`pluto-cli/{Cargo.toml,AGENTS.md}` and three `mutation-*` snapshots.

#### The other undecided branches, priced the same way

| Branch | → `master` | → renamed branch | Assessment |
|---|---|---|---|
| `review_overall` | 0 | 25 | Merge, per above |
| `feat/acp_agents` | **213** | **387** | **Do not merge.** See below |
| `feat/themes_revamp` | **212** | **366** | **Do not merge.** Design decision first |

**`feat/acp_agents` cannot be merged as a branch, and the rename is not why.**
It carries 20 genuinely unique commits — an external-agent ACP client driver,
activity-rail routing for external tools, agent-published usage/modes/commands,
agent-owned model selection with a real-terminal gate — across 74 `visor-cli`
files, 5 `visor-engine` files and a **new crate, `visor-acp-client`**. But its
merge base is `e04c4d3` (2026-08-06), *before* `3305adb refactor(ui): decompose
screen state`, which `master` absorbed and this branch builds on. So it conflicts
213 times with plain `master` — 143 of them add/add — with no rename involved.
The rename adds 174 more, mostly file-location, including a whole crate whose
name carries the old brand.

A 387-conflict merge is not a merge; it is a re-implementation with a misleading
provenance. **Recommendation: preserve the ref and port the 20 commits forward
deliberately**, onto the integrated master, feature by feature, after Phase F½.
`visor-acp-client` becomes `pluto-acp-client` as part of that port, not as part
of a conflict resolution. This is real product work and it is the largest
unmerged feature in the repository; it should be scheduled, not merged.

**`feat/themes_revamp`** is unchanged from the 2026-09-10 assessment: 212
conflicts with plain `master`, and it *deletes* every `themes/*.json` and both
studios, which the current test suite reads. It needs a product decision about
which theme architecture ships, not a merge.

#### Required gates after each integration step

Unchanged from section 8, plus: `cargo test --workspace --locked` (never
`-p` alone — see the feature-unification note), `cargo fmt --check`, both clippy
gates, `cargo check -p pluto-cli --all-targets --features bench`,
`cargo test -p pluto-tui --all-features --all-targets`, the `pluto-tui`
boundary scan, `mock_headless`, both tmux suites,
`PROPTEST_CASES=1024 … repaint_invariants`, and the Harbor suite with `ruff`,
`ruff format --check` and `mypy`. After step 2 specifically, re-run the strict
Harbor gate: `review_overall` changes `tools/bash.rs` and the sandbox, which is
exactly what that gate exercises.

Also after step 2, re-run the preserve-list check. `review_overall` touches
`sandbox.rs`, so the count of deliberate `visor` occurrences will move and the
Phase F exception table must be re-derived before Phase G reads it.

### Phase G — History rewrite

Decided 2026-09-10: the user is the only user, nothing is published, and `visor` must not appear even in `git log`. A full content rewrite of all history was chosen over a message-only pass, because message-only leaves `pluto-cli/` paths and code in every historical diff and blame.

**This phase runs exactly once, last, after Phases B–F are merged and green.** Rewriting before the rename lands means rewriting twice, and the second pass has to redo the first.

Preconditions, all of them. **Restated 2026-09-11** — Phase G does not start
until every one is true, and as of that date none of 1, 2, 5 or 6 is:

1. **`master` is integrated and validated.** Phase F½'s two merges are **done
   and green**, but on `integration/pluto-rename-and-security`, not on `master`.
   This precondition is met the moment that branch is fast-forwarded into
   `master`; until then a rewrite would rewrite a history that does not contain
   the work.
2. **The user has explicitly decided each retained ref and worktree.** See the
   recommendation table above; as of 2026-09-11 it is a proposal, not a
   decision, and nothing has been dropped. A rewrite changes every commit
   across **19** refs — 14 heads, 3 preservation refs, `refs/stash` and the
   leftover `refs/original/` namespace — and invalidates the HEAD of all **12**
   worktrees.
3. **No other session is working in this repository**, and the ones that were
   have stopped. The worktrees share one object store and one stash stack, and
   the three dirty worktrees are evidence that other sessions have been active.
4. **A fresh mirror backup**, taken after the integration merges rather than
   before them, with its path recorded in the PR. The 2026-09-11 mirror recorded
   below predates the merges and is not a substitute.
5. **An isolated rehearsal has succeeded.** `git clone --mirror` into a scratch
   directory, rewrite *that*, and run every check in "Verification" below
   against it. Only a clean rehearsal authorises the real run.

   **Status 2026-09-11: the rehearsal has been run and all eight checks pass.**
   The rule was corrected against the corpus, three defects were found and
   fixed in the process, and the restore recipe gained a required step. See
   "The rehearsal" below. This precondition is met **for the branch**; it must
   be re-run once `master` carries the work, since that changes the ref set the
   rewrite operates on.
6. `~/dev/visor-history-rewrite/preserved/` is not touched, moved, or cleaned. It is the only copy of three stashes, five dropped branch commits, and the `feat/slash_export` uncommitted work, whose base commit no longer exists in the repo. `--rollback` does not restore any of it. These are the **2026-08-15** stashes and are not the same three entries as today's `refs/stash`.

#### Inventory and branch decisions, read-only, taken 2026-09-10

930 commits and **16 refs**: 14 heads, plus `refs/stash` and one leftover `refs/original/refs/heads/fix/edit_tool` (479 commits, a backup namespace from the 2026-08-15 rewrite whose tip matches `backup/pre-msg-rewrite`). A rewrite must decide about all sixteen, not just the branches. Nothing below has been changed.

**Ancestry divergence badly overstates the real work.** "Ahead of master" counts every commit not reachable from master, including ones already applied to master under a different SHA. `git cherry` separates them:

| Branch | Ahead | Unique non-merge | Patch-equivalent | Merge commits | Unaccounted |
|---|---|---|---|---|---|
| `backup/pre-msg-rewrite` | 349 | 0 | 322 | 27 | 0 |
| `feat/model_persistence` | 330 | 0 | 304 | 26 | 0 |
| `fix/context_run_cost` | 262 | 0 | 240 | 22 | 0 |
| `feat/slash_new` | 188 | 0 | 175 | 13 | 0 |
| `feat/acp_agents` | 292 | 20 | 248 | 24 | 0 |
| `feat/themes_revamp` | 277 | 5 | 248 | 24 | 0 |
| `review_overall` | 31 | 31 | 0 | 0 | 0 |
| `feat/header_redesign` | 8 | 8 | 0 | 0 | 0 |

**What `git cherry` does not count.** It compares patch-ids of **non-merge commits only**, so every merge commit is invisible to both columns. The `Merge commits` column closes that gap — `ahead = unique + patch-equivalent + merges` exactly, for every branch — but it does not make those merges empty. A merge commit can carry a conflict resolution that exists in no other commit, and that resolution is real work that a patch-id comparison will never surface. So a zero in the unique column means *"no unique non-merge patch"*, not *"nothing here"*. Four branches carry 13–27 merges each that no one has read.

| Branch | What it appears to contribute | Recommendation |
|---|---|---|
| `backup/pre-msg-rewrite` | No unique non-merge patch; 27 merges unreviewed. Duplicated again by `refs/original/…/fix/edit_tool`. | Committed patches appear superseded; **pending merge-commit and dirty-worktree review** |
| `feat/model_persistence` | No unique non-merge patch; 26 merges unreviewed. Its worktree holds uncommitted work. | Committed patches appear superseded; **pending merge-commit and dirty-worktree review** |
| `fix/context_run_cost` | No unique non-merge patch; 22 merges unreviewed. No worktree. | Committed patches appear superseded; **pending merge-commit review** |
| `feat/slash_new` | No unique non-merge patch; 13 merges unreviewed. Its worktree holds 16 unstaged files. | Committed patches appear superseded; **pending merge-commit and dirty-worktree review** |
| `feat/acp_agents` | 20 unique commits: an external-agent ACP client driver, activity-rail routing for external tools, agent-published usage/modes/commands, agent-owned model selection with a real-terminal gate. A coherent feature. | **Merge or preserve deliberately** — the only branch with substantial unique product work |
| `feat/themes_revamp` | 5 unique commits that *replace* the theme system — see below | **Investigate; do not merge blind** |
| `review_overall` | 31 unique commits, no merges, tip `build(xtask): run pluto-cli's cheap …` dated today | **Investigate** — recent and entirely unique |

Nothing here is a recommendation to delete a ref. No branch should be dropped until its merge commits have been read and any dirty worktree on it has been backed up.

#### Inventory refresh, read-only, 2026-09-11

**As of 2026-09-11 the repository holds 19 refs**, not 16: three
`refs/heads/preserve/*` were created that day to make the stash commits durable.
See "Preservation refs" below. The paragraph that follows was written before
them.

**933 commits, 16 refs at the time of the scan, still 12 worktrees.** The three extra commits are
this branch's own; no ref appeared or vanished. The 2026-09-10 table covered
**8 of the 14 heads**. The six it did not name are decided below, and five of
them turn out to be trivial.

| Ref | Ahead of master | Finding |
|---|---|---|
| `feat/header_redesign_kimi` | 0 | Tip **is** `master` (`ac58823`), exactly. Its worktree is dirty. |
| `feat/models_sync` | 0 | Ancestor of `master` |
| `feat/themes_v2` | 0 | Ancestor of `master` |
| `ref/review_1` | 0 | Ancestor of `master` |
| `ref/screen` | 0 | Ancestor of `master`; it is the `3305adb` this work started from |
| `refs/original/…/fix/edit_tool` | 349 | Tip is `9c0e3de`, **byte-identical** to `backup/pre-msg-rewrite`'s tip. A duplicate ref, not a second body of work. |

Five ancestors and one duplicate carry **no commit that `master` lacks**.
Dropping those refs loses no committed content. What they do carry is a name and
a worktree, and `feat/header_redesign_kimi`'s worktree is not empty — see below.

#### The merge-commit review, done mechanically — 2026-09-11

The 2026-09-10 note left "13–27 merges each that no one has read" as the reason
four branches could not be called superseded. That is now settled, and the
answer is much smaller than the count suggested.

`git diff-tree --cc` is the wrong instrument: it shows every hunk that differs
from *both* parents, which an ordinary automatic merge of two overlapping edits
also produces. It flagged 14 of `backup/pre-msg-rewrite`'s 27 merges, and that
number means nothing. The right question is whether the recorded tree is one a
machine could have produced, so each merge was **replayed**:
`git merge-tree --write-tree <p1> <p2>`, compared against the merge's own tree.

| Branch | Merges | Replay reproduces the tree exactly | Carries a real conflict resolution |
|---|---|---|---|
| `backup/pre-msg-rewrite` | 27 | 22 | 5 |
| `feat/model_persistence` | 26 | 21 | 5 |
| `fix/context_run_cost` | 22 | 18 | 4 |
| `feat/slash_new` | 13 | 11 | 2 |
| `feat/acp_agents` | 24 | 20 | 4 |
| `feat/themes_revamp` | 24 | 20 | 4 |

**The sets are nested, so there are five distinct commits in total**, not 24. In
ancestry order:

| Merge | Date | Files a human had to resolve |
|---|---|---|
| `90bdea0` merge(providers): integrate onboarding into master | 08-13 | `visor-cli/src/bin/visor-theme-watch.rs` (modify/delete) |
| `0a14377` merge: integrate prompt steering | 08-13 | `docs/plans/done/PROMPT_TURN_BUDGET_REDESIGN_PLAN.md`, `visor-cli/src/bin/visor-theme-watch.rs` (modify/delete), `visor-cli/src/runtime/headless.rs`, `visor-cli/src/ui/test_utils.rs` |
| `20dfdcc` merge(master): integrate master changes | 08-15 | `visor-engine/src/store/sqlite.rs` |
| `ce9e9b4` merge(master): integrate theme rename and web-search approval | 08-17 | `visor-engine/src/tools/mod.rs` |
| `2953b43` Merge branch 'master' into ref/design_revamp | 08-27 | `visor-cli/src/runtime/headless.rs`, `visor-cli/src/ui/screen/agent.rs`, `visor-engine/src/agent/budget.rs` |

All five are ancestors of `backup/pre-msg-rewrite` and **none is reachable from
`master`**. So: **retaining `backup/pre-msg-rewrite` preserves every unique
merge resolution on all six branches.** The merge histories of
`feat/model_persistence`, `fix/context_run_cost`, `feat/slash_new`,
`feat/acp_agents` and `feat/themes_revamp` contain nothing it does not.

That reduces the unread material from 116 merge commits to **five commits and
nine files**. It does not by itself say the resolutions are still wanted —
`visor-theme-watch.rs` no longer exists and two of the five are resolutions
*against* master's line — but it makes the reading a bounded task instead of an
open-ended one.

**Patch equivalence still does not make a branch disposable, and this does not
change that.** It narrows *which* evidence is missing.

#### Dirty worktrees, re-inventoried 2026-09-11

| Worktree | Branch | Unstaged | Untracked | What it holds |
|---|---|---|---|---|
| `visor-feat-header_redesign_kimi` | `feat/header_redesign_kimi` (= `master`) | 83 files, +128/−98 | `docs/pluto-brand-exploration.html` | Almost entirely snapshot churn plus `ui/components/status.rs`; the untracked HTML is brand-exploration work that exists nowhere else |
| `visor-feat-slash_new` | `feat/slash_new` | 16 files, **+895/−11** | — | The largest uncommitted body in the repo: `control.rs`, `runtime/effects.rs`, `event_loop.rs`, the command layer, `agent/runner.rs` and a tmux test |
| `visor-feat-model_persistence` | `feat/model_persistence` | 4 files, +292 | `pty_capture.py` | `pluto-tui` `driver.rs`/`term.rs` plus `regression_seeds.rs` and a resize-reflow test |
| `visor-feat-header_redesign` | `feat/header_redesign` | 10 files | 4 | This work |

The other eight worktrees are clean. Note the shape of the problem on
`feat/header_redesign_kimi`: the **ref** is provably disposable (it is `master`)
while the **worktree** is not. The two decisions are separate.

#### `refs/stash` — read and decided, 2026-09-11

Inspected by path and stat only, per the constraint below. **No entry touches
any `.env`, `credentials.toml`, or otherwise key-shaped path**, so none of the
three needs the redacted handling the leaked-keys note calls for.

| Entry | Date | Content | Finding |
|---|---|---|---|
| `stash@{0}` `4c79432` | 08-18 | 9 files, +68/−6 | The `/effort` command WIP, re-stashed one day later onto a base carrying one more command (the registry assertion moves 13→14 rather than 12→13) |
| `stash@{1}` `bc0d6da` | 08-17 | 9 files, +68/−5 | **The same work**, one revision older. Its untracked half adds `PERMISSION_RULE_GRANTS_RESEARCH_PLAN.md` and two `.cast` recordings |
| `stash@{2}` `fe673dd` | 08-15 | 21 files, **+648/−103** | The `/resume` overlay WIP, plus untracked `ui/session_picker.rs` and `ui/components/session_picker.rs` |

Two conclusions, both mechanical:

1. **`stash@{0}` is the only copy of the `/effort` command in the repository.**
   `EFFORT_COMMAND` (`visor.reasoning.effort`, `/effort`, "choose reasoning
   effort for the current model") appears in **zero** of the 14 heads — not in
   `master`, not on this branch. It is unshipped, unique work. `stash@{1}` is
   the same change one revision behind, so `stash@{0}` supersedes it; the only
   thing `stash@{1}` adds is its untracked files, and the research plan among
   them *did* land in history (`a470b64`, later archived).
2. **`stash@{2}`'s headline is superseded.** Both `session_picker.rs` files it
   carries untracked now exist in `master`, and `feat/slash_new`'s tip is
   `feat(ui): add the /resume overlay and label each session's workspace`. Its
   648 lines may still contain unique fragments; its reason for existing does
   not.

#### Recommendations per ref and worktree — for the user to accept or overrule

None of this has been acted on. Nothing was deleted, moved, stashed or popped.

| Ref / worktree | Recommendation |
|---|---|
| `master`, `feat/header_redesign` | Keep. Active. |
| `backup/pre-msg-rewrite` | **Keep through the rewrite.** It is the single ref that preserves all five unique merge resolutions. Revisit only after those five commits are read. |
| `refs/original/…/fix/edit_tool` | **Drop.** Byte-identical tip to `backup/pre-msg-rewrite`, which is kept. A duplicate of a preserved ref preserves nothing extra. |
| `feat/models_sync`, `feat/themes_v2`, `ref/review_1`, `ref/screen` | **Drop the refs.** Each is an ancestor of `master`; every commit survives in `master`. Worktrees clean. |
| `feat/header_redesign_kimi` | **Drop the ref** (it *is* `master`) — but **back up the worktree first**: `docs/pluto-brand-exploration.html` is untracked and exists nowhere else. |
| `feat/acp_agents` | **Merge or preserve deliberately.** Unchanged: 20 unique commits of real product work. Its 4 conflict-merges are all in `backup/pre-msg-rewrite`. |
| `feat/themes_revamp` | **Design decision, not a merge.** Unchanged: it replaces the theme architecture Phase D shipped. |
| `review_overall` | **Investigate.** 31 unique commits, no merges, tip dated 2026-09-10 and still named `visor-cli`. The only unreviewed body of recent unique work. |
| `feat/model_persistence`, `fix/context_run_cost`, `feat/slash_new` | **Refs are droppable once their worktrees are backed up.** No unique non-merge patch, and every conflict resolution they hold is in `backup/pre-msg-rewrite`. `feat/slash_new`'s worktree holds +895 lines and `feat/model_persistence`'s +292; those are the reason to pause, not the refs. |
| `stash@{0}` | **Preserve.** Sole copy of `/effort`. Worth landing as a branch rather than leaving on a shared stack another session can pop. |
| `stash@{1}` | **Droppable after `stash@{0}` is preserved**, except the two `.cast` recordings if those are wanted. |
| `stash@{2}` | **Preserve until read.** Superseded in purpose, 648 lines unread. |

**DECIDED 2026-09-11 — all 20 refs are retained and rewritten. None is
deleted.** That includes `backup/pre-msg-rewrite`, the leftover
`refs/original/refs/heads/fix/edit_tool`, the five refs that are ancestors of
`master`, and the three `preserve/*` branches. The table above is kept for its
evidence, not as an open question: it is not a decision waiting to be made, and
nothing in Phase G is blocked on it. Any future cleanup is separate work,
after the rewrite.

#### Preservation refs — created 2026-09-11

The stash stack was left completely untouched: all three entries are still on it
at the same commit ids, in the same order. What changed is that each is now
*also* named by a branch, so it survives a `gc` and is carried by a rewrite:

| Ref | Commit | Was |
|---|---|---|
| `preserve/stash-effort-command-2026-08-18` | `4c79432c…` | `stash@{0}` |
| `preserve/stash-effort-command-2026-08-17` | `bc0d6dac…` | `stash@{1}` |
| `preserve/stash-resume-overlay-2026-08-15` | `fe673dd0…` | `stash@{2}` |

Under `refs/heads/` deliberately, not a private namespace: Phase G must not have
to be told about them, and a tool that walks branches sees them.

**All three parents of each are now ref-reachable**, verified with reflogs
ignored — 11 commits in total: the three stash commits, their three base
commits, their three index commits, and the **two untracked-file commits** that
only `stash@{1}` and `stash@{2}` have. Both untracked trees still resolve and
list their files: `PERMISSION_RULE_GRANTS_RESEARCH_PLAN.md` plus two `.cast`
recordings for one, and the two `session_picker.rs` files plus a `.cast` for the
other. `stash@{0}` has no third parent — it carries no untracked files.

This closes the hazard recorded below: `refs/stash` named only `stash@{0}`, and
the other two were reachable solely through the stash reflog, which a rewrite
does not carry and a later `gc` prunes.

**Rewrite inventory, updated.** Phase G must now decide about **19 refs**: 14
heads, the 3 preservation refs, `refs/stash`, and
`refs/original/refs/heads/fix/edit_tool`. The three preservation refs are
**keep, unconditionally** — they are the only named copies of that work.

A separate note for the rewrite: `git fsck --unreachable --no-reflogs` reports
unreachable commits unrelated to the stashes. They are pre-existing and nothing
here depends on them, but a rewrite plus `gc` will remove them, so anything
wanted from that set must be named by a ref first.

#### Backups taken — 2026-09-11

All under `~/dev/pluto-phase-g-backups/2026-09-11/`, mode `700`, separate from
the 2026-08-15 backups and from `~/dev/visor-history-rewrite/preserved/`, which
was not touched.

| Path | What it is |
|---|---|
| `repo-mirror.git` | Full mirror as of the morning of 2026-09-11: **16 refs**, `refs/stash` at `4c79432c…`, `refs/original/…`, `fsck` clean. The restore verification below was run against this one. |
| `repo-mirror-refreshed.git` | Retaken after the preservation refs and the three follow-up commits: **19 refs**, `feat/header_redesign` at `af6dbe9`, `fsck` clean, not hardlinked |
| `repo-mirror-integrated.git` | Retaken after the integration: **20 refs**, contains `integration/pluto-rename-and-security` at `1c7f5f29`, `fsck` clean, not hardlinked |
| `pluto_rename_filter.py`, `run_rewrite.py` | The corrected substitution and its filter-repo driver, as rehearsed |

**The three snapshots are different stages and are not interchangeable.**

| Snapshot | Refs | Has the preserve refs? | Has the integration? |
|---|---|---|---|
| `repo-mirror.git` | 16 | no | no |
| `repo-mirror-refreshed.git` | 19 | yes | **no** |
| `repo-mirror-integrated.git` | 20 | yes | yes |
| the rehearsal clone | 20 | yes | yes |

The 19-ref backup **does not contain the integration commits** — `1c7f5f29` is
absent from it — so it is not the fresh backup Phase G's precondition 4 asks
for. `repo-mirror-integrated.git` is, for the branch; the **final** backup must
still be retaken after `master` is fast-forwarded, because until then `master`
itself does not contain the work.
| `stash-0/worktree-vs-base.patch` | `stash@{0}`'s WIP against its base, addressed by commit id |
| `stash-0/index-vs-base.patch` | Its index state (second parent) |
| `stash-0/base-tree.tar.gz` | The full tree of base `0f9382fe…`, so the patch applies even after a rewrite |
| `stash-0/stash-tree.tar.gz` | The stash's own tree |
| `worktrees/<name>/` | Per dirty worktree: `head.txt`, `branch.txt`, `status.txt`, `staged.patch`, `unstaged.patch` (both `--binary`), `untracked.tar.gz` |

**The mirror was hardlinked and is not any more.** `git clone --mirror` from a
local path hardlinks the object store, so the first mirror shared inodes with
the live repository — a backup that is the same bytes as the thing it backs up.
It was replaced with a content copy (distinct inode, link count 1 on both
sides). A `--no-hardlinks` clone was **not** the fix: that transfers only
*reachable* objects, which would have dropped `stash@{1}` and `stash@{2}`
entirely. All three stash commits are confirmed present in the mirror.

**A Phase G hazard this exposed — and which did not materialise.**
`refs/stash` names only `stash@{0}`; `stash@{1}` (`bc0d6da…`) and `stash@{2}`
(`fe673dd…`) are reachable only through the stash reflog. The concern was that a
rewrite would not carry that reflog and a subsequent `gc` would prune both,
silently destroying two of three stashes while "`refs/stash` is preserved"
remained technically true.

> **Corrected 2026-09-11.** `git-filter-repo` 2.47.0 *did* carry the reflog —
> all three entries survived the live run untouched in order and content. The
> reasoning above still holds for a `gc` without a rewrite, and the mirror plus
> the `preserve/*` branches remain the backstop, but the specific claim that a
> rewrite drops the reflog was wrong. See Phase G's stash section.

**Recoverability verified, in isolation, without touching the originals.** Each
worktree backup was restored into a scratch directory by cloning the mirror
alone, checking out the recorded HEAD, applying the patches and unpacking the
untracked archive:

| Worktree | HEAD restored | Files compared | Content mismatches | Dirty set identical |
|---|---|---|---|---|
| `visor-feat-header_redesign_kimi` | `ac588232…` | 84 | 0 | yes |
| `visor-feat-slash_new` | `510316ce…` | 16 | 0 | yes |
| `visor-feat-model_persistence` | `16bc3344…` | 5 | 0 | yes |

`docs/pluto-brand-exploration.html` — the untracked file that exists nowhere
else — restores byte-identical (`18d89b99…`). All three source worktrees report
the same dirty counts after the exercise as before it: 84, 16 and 5.

#### `stash@{0}` — the `/effort` command, and how to recover it

Read but not applied, popped or dropped. Addressed throughout by its commit id
`4c79432c339957e44f37e9c2525bd23645f888e7`, never by `stash@{0}`, because the
stack is shared and another session can shift the index under it.

Structure: base `0f9382fe…` (`fix(cli): preserve multiline terminal pastes`,
2026-08-18), index parent `67abc4d7…`, no third parent — **no untracked files**.
Nine files, +68/−6.

What it adds: `EFFORT_COMMAND = "visor.reasoning.effort"`, invoked as
`/effort`, described as "choose reasoning effort for the current model"; a
`BuiltInCommand::Effort { effort: Option<ReasoningEffort>, persist: bool }`; a
`DispatchPlan::Effort` arm; `off` as a value; and the registry-size assertion
moving 12 → 13. `visor-engine/src/config.rs` gains the supporting 12 lines. The
engine validates whether the model supports the effort; the command does not.

**Recommended recovery, when you want it — not done here:**

```sh
# 1. Make the stash commit reachable by a ref, so gc and the Phase G rewrite
#    both carry it. One command, and it is the step that stops the loss.
git branch preserve/effort-command-wip 4c79432c339957e44f37e9c2525bd23645f888e7

# 2. Port it onto the renamed tree in a scratch worktree, not in place.
git worktree add ../pluto-effort-command feat/header_redesign
git -C ../pluto-effort-command apply --3way \
  ~/dev/pluto-phase-g-backups/2026-09-11/stash-0/worktree-vs-base.patch
```

Step 2 will not apply cleanly: the patch is against `visor-cli/` paths that no
longer exist, and the registry-count assertion is against a 12-command registry.
Expect to redirect five paths and re-derive the count. The patch is small enough
that this is a ten-minute port, and `base-tree.tar.gz` gives the exact tree it
was written against if a three-way merge needs the base.

Step 1 is worth doing **before** Phase G regardless of when the port happens: a
branch is a ref, and Phase G rewrites all refs, so the work is carried through
rather than left behind in a reflog.

#### `review_overall` — investigated 2026-09-11, recommendation: merge, after the rename lands

31 unique commits, no merges, branched from `2c41103` (the `feat/models_sync`
tip, an ancestor of `master`), tip `ffa8aec` dated 2026-09-10. **77 files,
+7515/−511, and +96 test functions with none removed.** Nothing in it is in
`master`: the patch-equivalent count is zero.

**What it is: a public-release-readiness security and robustness review**, in
three passes — findings recorded (`d4a4092`), fixed, re-reviewed
(`c684368` → `ae13842`), then corrected again (`015160f`). The unique behaviour,
grouped:

| Area | Commits |
|---|---|
| Credentials and state | credential write no longer replaces a store it could not read; TOML document kept out of parse diagnostics; one private-file policy for owned directories; config/state given a durable locked persistence boundary |
| Logging privacy | the default log stops keeping a copy of the conversation; payload logging moved behind an opt-in env var |
| Providers | enforceable byte limits on provider input; stream errors and premature EOF no longer read as finished turns; wire types kept out of the default public API; credential exclusions published with the registry that reads them |
| Tools and sandbox | workspace root made private and its resolution fallible; file reads bounded by the configured limit rather than by the file; bash runner put under the deadline and cleanup guard; mutation workers supervised so cancellation cannot outlive a turn; sandbox denies writes to credentials, toolchains and tool configuration |
| TUI | control sequences stripped from text the renderer does not own; truncation helpers kept inside their budget; reset colour encoded as the standalone default parameter; the virtual terminal made a usable Unicode oracle |
| Agents / build / CI | unloadable discovered agent reported instead of discarding the rest; CRLF agent files parsed at the right byte offsets; the Rust version the dependency graph needs declared; the full gate run on both systems |

Tests it brings: `visor-cli/tests/config_migrate.rs` and
`relative_config_paths.rs` (new), `visor-engine/tests/fs_allocation_limits.rs`
(new), plus additions to `mock_headless.rs`, `tmux_interrupts.rs`,
`agent_fsm_test.rs`, `regression_seeds.rs`, `model_invariants.rs`, four updated
snapshots and a `repaint_invariants` proptest regression seed. New modules:
`pluto-engine/src/{persist,log_capture,toml_diagnostic}.rs`,
`pluto-tui/src/sanitize.rs`.

**Overlap with the current tree: essentially none, and that is the problem.**
None of these fixes exist here. Two of them are *about* the legacy name and
collide with the locked clean break:

- `c720099 fix(config): stop first launch importing a repository's visor.toml`
  is a real vulnerability fix — a hostile repository could plant a `visor.toml`
  and have it imported into the user's global config on first launch. The fix
  makes the import an explicit `visor config migrate` command. The current tree
  has **no workspace-local config import at all** (`grep` finds neither
  `migrate_workspace_config` nor any `pluto.toml` import), so the vulnerability
  is absent here — but so is the deliberate migration command, and the clean
  break says Pluto imports nothing. **Take the fix's absence, not its
  mechanism**: do not port `visor config migrate`.
- `VISOR_LOG_PAYLOADS` must become `PLUTO_LOG_PAYLOADS`, and `69d65a7 fix(cli):
  provision ~/.visor explicitly on the headless path` becomes `~/.pluto`. Both
  are mechanical under section 4's policy.

**Rename conflict surface, computed not guessed.** `git merge-tree` of
`review_overall` into `feat/header_redesign` reports **25 conflicts across 77
files**. Rename detection follows most paths, so the content conflicts are
already reported under `pluto-*`. Two categories need hand work:

- **Eight file-location conflicts.** Every *new* file review_overall adds lands
  under `visor-cli/`, `visor-engine/` or `visor-tui/` and must be relocated:
  `tests/config_migrate.rs`, `tests/relative_config_paths.rs`,
  `src/log_capture.rs`, `src/persist.rs`, `src/toml_diagnostic.rs`,
  `tests/fs_allocation_limits.rs`, `src/sanitize.rs`.
- **One modify/delete on `visor-cli/src/paths.rs`** — the rename moved it and
  review_overall modified it, so git leaves review_overall's version at the old
  path. This is the file carrying four preserve-list entries. Resolving it by
  taking the incoming version would reinstate `visor-cli/src/paths.rs` as a
  second, stale copy of the resolver. Resolve it by hand, onto
  `pluto-cli/src/paths.rs`.

The rest are ordinary content conflicts in `bootstrap.rs`, `headless.rs`,
`config.rs`, `effects.rs`, `session.rs`, `acp.rs`, `tools/bash.rs`,
`xtask/src/main.rs`, `Cargo.lock`, `pluto-cli/AGENTS.md` and three snapshots.

**Recommendation: merge it, but after the rename is committed, and not as one
commit.** It is the only unreviewed body of recent unique work, it is entirely
security and robustness fixes, it adds 96 tests and removes none, and leaving it
unmerged means shipping a rename of a codebase whose known findings are still
open. Merging it *now*, into an uncommitted tree, would interleave 25 conflict
resolutions with the rename's own diff and make both unreviewable. **Not merged
here**, per instruction. Sequence it after Phase F closes and before Phase G, so
the rewrite has one history to rewrite rather than two.

**`feat/themes_revamp` is not a parallel Ember; it is a different theme architecture.** Its `feat(theme): replace eight bundled palettes with three modes and eleven roles` deletes every `themes/*.json`, deletes both studios, and rewrites `scripts/theme_contrast.py`; `Add ember` then adds `EmberDark`/`Ember` as Rust enum variants under an elevation model, with values (`#1E1E2E`, `#1A190B`) that are not Ember's published palette. Phase D shipped the opposite: Ember as two nine-role JSON assets in the existing catalog, values verified against upstream, contrast-checked, with the studios kept because `pluto-tui`'s tests read them. The two cannot both be true. Merging this branch would delete files the current test suite depends on. It needs a design decision, not a merge.

**Master's one extra commit collides with this branch head-on.** `ac588232f fix(theme): fall back gracefully on invalid startup themes` rewrites `resolve_initial_theme` in `bootstrap.rs` — the same function Phase D changed — and the two are semantically opposed:

Both tables below describe this branch **as it stood before the resolution at
the end of this section**; they are the comparison the decision was made from,
not the current behaviour.

| | master `ac588232f` | this branch, before |
|---|---|---|
| Signature | `Result<(Theme, ThemeSelection, Option<String>)>` | `Result<(Theme, ThemeSelection)>` |
| Unresolvable configured theme | warns, falls back, surfaces `⚠ …; using kanagawa-wave.` | typed error |
| Invalid `--theme-file` | falls back | error with context |
| Which selection degrades | all of them | only the default |

Master also adds five lines in `event_loop.rs` to display that warning and a 41-line tmux test asserting the graceful path.

**Behaviour, case by case — the two implementations agree on only one of three:**

| Startup condition | master `ac588232f` | this branch, before |
|---|---|---|
| `[theme] name = "nope"` — a configured name that does not resolve | Warns, falls back to `kanagawa-wave`, shows `⚠ …; using kanagawa-wave.` Session starts. | **Typed error**, `configured theme name is unavailable`. Session does not start. |
| `--theme-file /nope.json` — an explicit file that does not load | Warns, falls back the same way. Session starts. | **Typed error** with context, `failed to load theme file …`. Session does not start. |
| The default theme is unavailable (catalog empty) | Warns, falls back to `kanagawa-wave`; if that also fails, hard-coded `Theme::dark()` | Same |

**Recommended policy: master's.** A theme is cosmetic, and refusing to start over one is disproportionate to the harm — especially for `[theme] name`, which a user may have typed months ago and forgotten. AGENTS.md's rule is that a fallback must never be *silent*, not that it must be fatal, and master's visible `⚠` banner plus the `tracing::warn!` satisfies it. It is also the newer, deliberate change and it already carries a real-terminal test. The failure is close to unreachable now in any case: since Phase D the catalog is compiled in, so `ember-dark` resolves without touching the filesystem.

Two things must carry over from this branch when the conflict is resolved:

1. "Is this the default?" must key off `ThemeConfig::default_name()`, not the hardcoded `"dark"` / `"kanagawa-wave"` alias, which no longer names the default.
2. The fallback target should be reconsidered: falling back to `kanagawa-wave` when `ember-dark` is what failed is reasonable *because it is a different theme*, but that is now a deliberate choice rather than "fall back to the default".

**Tests each choice requires.** Taking master's policy: keep its tmux test; update `the_default_theme_uses_the_hard_coded_startup_fallback_without_bundled_assets` for the 3-tuple signature; **delete** this branch's assertion that an explicitly configured unknown theme is an error, and add one that it warns and starts; keep `the_shipped_catalog_resolves_the_default_to_ember_dark`. Taking this branch's policy instead: master's tmux test must be deleted or inverted, and a test is needed that a bad `--theme-file` aborts before the terminal is set up — which is the failure mode `runtime/onboarding.rs` documents as the worst one, since the form that fixes the problem cannot be reached from the failure that requires it.

**Resolved 2026-09-10: master's policy, implemented on this branch.** Not by
merging `ac588232f` — it was read only, and its diff is against `visor-cli`
paths that no longer exist. `resolve_initial_theme` now returns
`(Theme, ThemeSelection, Option<ThemeFallback>)`, every unusable startup theme
warns and starts, and `event_loop` cements the notice beside the experiment
notices. Merging master will still conflict on the return type; the conflict is
now a mechanical one, and this branch's side is the policy to keep.

Both carry-overs from this branch are honoured, and the fallback target was
reconsidered as the second one asked:

1. The default is `ThemeConfig::default_name()` throughout; no `"dark"` or
   `"kanagawa-wave"` alias stands in for it.
2. The chain is *default first, `kanagawa-wave` second*, not master's flat
   `kanagawa-wave`. A typo'd `[theme] name` should land on the product's own
   default, not on an unrelated Kanagawa palette; `kanagawa-wave` is the last
   resort precisely for the case where `ember-dark` is what failed, where
   substituting the default for itself would be no substitution at all. The
   candidate list is a fixed-size array, so the chain is finite by construction
   and still ends at the hard-coded `Theme::dark()`.

One deliberate divergence from master: argument *syntax* still aborts.
`--theme-file` with no path, or given twice, is a malformed command line rather
than an unavailable theme, and `theme_file_arg`'s existing validation is
unchanged.

Tests, per the list above: master's tmux case is present as
`an_unusable_startup_theme_warns_and_leaves_the_session_usable`, covering the
configured name, the configured file and an explicit `--theme-file`;
`the_default_theme_uses_the_hard_coded_startup_fallback_without_bundled_assets`
is updated for the 3-tuple; `the_shipped_catalog_resolves_the_default_to_ember_dark`
is kept and now also asserts no substitution occurred; the assertion that an
unknown configured theme is an *error* is replaced by one that it warns and
starts.

Mutation evidence, three rounds:

| Mutation | Caught by |
|---|---|
| Configured/flagged failures return a typed error again | 4 unit tests **and** the tmux case |
| The notice is computed but never cemented | **tmux only** — all 12 unit tests stayed green, which is why the terminal case is not redundant |
| `(!failed_default)` inverted in the candidate array | 2 unit tests and the tmux case |

The third was drawn from the code — the condition that selects the first
candidate — rather than from the list of failures already understood.

Gates: workspace tests 1504 passed / 2 ignored; `cargo fmt --check`, both
clippy gates, `cargo check -p pluto-cli --all-targets --features bench`,
`mock_headless`, both tmux suites and the `pluto-tui` boundary scan all green.
`PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants --locked`
**passed in 13.99 s**, run by the reviewer — the implementation session could
not set the environment variable, so an earlier note here that the heavy pass
was skipped is superseded.

#### Dirty worktrees, and how their content survives Phase G

Inventoried without modification. The three stash entries are **repository-wide**, not per-worktree — the same stack is visible from every worktree, and other sessions can push or pop it.

| Worktree | Branch | Staged | Unstaged | Untracked |
|---|---|---|---|---|
| `visor-feat-header_redesign_kimi` | `feat/header_redesign_kimi` | 0 | 83 | 1 (`docs/pluto-brand-exploration.html`) |
| `visor-feat-slash_new` | `feat/slash_new` | 0 | 16 | 0 |
| `visor-feat-model_persistence` | `feat/model_persistence` | 0 | 4 | 1 (`pty_capture.py`) |
| shared `refs/stash` | — | 3 entries, dated 2026-08-15/17/18 | | |

A rewrite does not touch files in a working tree, but it invalidates the commit each worktree's HEAD names, and re-creating a worktree over uncommitted changes is how they get lost. Back up per worktree, **before** the rewrite and without `git stash` (the stack is shared and another session may pop it):

```sh
# per dirty worktree, into a directory outside the repo
git -C "$wt" diff --cached            > "$dest/staged.patch"     # empty here
git -C "$wt" diff                     > "$dest/unstaged.patch"
git -C "$wt" ls-files -o --exclude-standard -z \
  | xargs -0 tar -C "$wt" -czf        "$dest/untracked.tar.gz"
git -C "$wt" rev-parse HEAD           > "$dest/head.txt"
```

Restore after the rewrite, against the *rewritten* commit that corresponds to the recorded HEAD — `git-filter-repo` writes that mapping to `.git/filter-repo/commit-map`, so translate `head.txt` through it rather than assuming the SHA survived:

```sh
new=$(awk -v old="$(cat "$dest/head.txt")" '$1==old {print $2}' .git/filter-repo/commit-map)
git worktree add "$wt" "$new"
git -C "$wt" apply "$dest/unstaged.patch"
tar -C "$wt" -xzf "$dest/untracked.tar.gz"
```

#### `refs/stash` and `refs/original` — preserve until understood

Both are **preserved, not dropped**, and neither has been inspected beyond its subject line.

- `refs/stash` holds three entries dated 2026-08-15/17/18, subjects referring to a multiline-paste fix, effort-command WIP, and a `/resume` overlay. The stack is repository-wide and other sessions can push or pop it.
- `refs/original/refs/heads/fix/edit_tool` is 479 commits, a backup namespace left by the 2026-08-15 rewrite; its tip matches `backup/pre-msg-rewrite`.

Neither is safe to drop on the strength of a subject line: a stash can be the only copy of work, and the leaked-keys note records that `~/dev/visor-history-rewrite/preserved/` is the only copy of three stashes and five dropped commits — which may or may not be these. **Remaining requirement:** read each entry's diff and decide, then record the decision here before Phase G runs.

One constraint on that reading. The leaked-keys note records that `.env` blobs with live, still-unrotated provider keys existed in history before the 2026-08-15 purge. When reviewing old refs, inspect *paths and stats* — `git show --stat`, `git diff --name-only` — and do not print blob contents of anything resembling `.env`, `credentials.toml`, or a key-bearing file. The keys are unrotated, so echoing one into a terminal or a log re-exposes it.

#### The preserve list — read this before writing any substitution

Four places in the **current** tree contain `visor` on purpose. A blanket substitution destroys them, and in one case destroys them silently:

```rust
// today
vec![home.join(".pluto"), home.join(".visor")]
// after a blanket visor -> pluto
vec![home.join(".pluto"), home.join(".pluto")]
```

That is the legacy-credential denial collapsing to a duplicate, which removes the protection entirely. The test guarding it asserts `root.ends_with(".visor")`, and the same pass rewrites that to `.ends_with(".pluto")` — so it still passes. The rewrite would delete a credential protection and leave a green suite behind it. This is the `f(g())` trap at history scale: the substitution edits both the claim and its evidence.

These literals must survive substitution verbatim, wherever they appear:

| Literal | Where | What it protects |
|---|---|---|
| `vec![home.join(".pluto"), home.join(".visor")]` | `sandbox::protected_state_roots` | Both roots denied to a confined shell |
| `home.join(".pluto"), home.join(".visor")` and `home.path().join(".pluto"), home.path().join(".visor")` | sandbox tests | The denial exercised on both roots |
| `root.ends_with(".visor")` | sandbox tests | That the legacy root is still in the list |
| `PathBuf::from("/Users/tester/.visor")` | sandbox tests | Seatbelt profile fixture |
| `.join(".visor")` and `".visor/config.toml"` inside `paths::tests` | `paths.rs` | That the resolver ignores legacy state |
| ``` `~/.visor` is never consulted ``` and `resolver consulting `~/.visor`` | `paths.rs` | Prose that inverts into a lie: substituted, the doc comment on `from_home` reads "`~/.pluto` is never consulted" |
| ``A `visor.db` left there`` | `headless.rs` | Comment naming the file that is not opened |

Verified 2026-09-10 that each of these matches the current source exactly — 12 occurrences in `sandbox.rs`, 4 in `paths.rs`, 1 in `headless.rs`, which reconciles with the exception table in Phase F. A preserve list that does not match is worse than none, so re-run that check immediately before the rewrite.

**Re-verified 2026-09-11, unchanged.** `sandbox.rs` 12, `paths.rs` 4,
`headless.rs` 1 — and a scan for `visor` *not* preceded by a letter across every
tracked file returns those 17 lines and nothing else outside the two rename
documents. No tracked path contains `visor`. The other tracked files that match
a case-insensitive `visor` — `SECURITY.md`, `docs/plans/exploration/05-search.md`,
`ui/components/transcript/render.rs`, `pluto-engine/src/context.rs`,
`models/cache.rs`, `tools/fs/read.rs` — match only the protected-word family
(`advisory`, `advisories`, `divisor`), which is the point of anchoring the
pattern on a non-letter rather than on a list of words. The `supervisor` half of
that family still appears nowhere in the current tree; its only occurrences in
the repository are inside this document. This is a point-in-time result and must
be re-run again immediately before the rewrite.

Each is textually distinct from the historical production use of `.visor` — the pair forms carry `.pluto` beside them, and `roots`, `/Users/tester` and the `paths::tests` body did not exist before the rename — so protecting these exact strings does not accidentally preserve old commits where `.visor` was the real state root and *must* become `.pluto`.

Rewrite rules:

- All refs, including `backup/pre-msg-rewrite`. A ref left out is a ref that still has the old name.
- Rename paths `visor-{cli,engine,acp,tui}/` to `pluto-*/` throughout history, and the snapshot files carrying the `visor_cli__` prefix.
- Replace text in blobs and messages case-wise: `visor`→`pluto`, `Visor`→`Pluto`, `VISOR`→`PLUTO`, **except** the preserve list above and the protected-word family below.
- **The replacement must be identifier-aware, not a substring pass.** `advisory` contains `visor`; a blind `s/visor/pluto/gi` turns it into `adplutoy`. The full set across all 923 commits, scanned 2026-09-10, is: `advisory`, `advisories`, `advisory_reserve`, `PARTIAL_READ_ADVISORY`, `a_complete_read_carries_no_advisory`, `a_tiny_budget_drops_the_advisory_rather_than_failing`, `supervisor`, `MutationSupervisor`, `StartupSupervisor`, and `a_settled_supervisor_hands_out_a_fresh_token`.

  `divisor` joins them (`pluto-engine/src/context.rs`), found during the Phase E sweep and missed by the 2026-09-10 scan because that scan searched for `advisor|supervisor|improvisor` by name instead of for the pattern. Scan for `visor` preceded by a letter, not for a list of words you thought of.

  The `supervisor` half of that list appears **only in history** — those types were deleted before the current tree. A pattern validated against a working-copy grep would therefore look correct and still corrupt `MutationSupervisor` into `MutationSuperpluto` in a hundred old commits, where nothing compiles it and no gate would ever notice. Anchor the pattern on `visor` not preceded by a letter, and re-run this scan immediately before the rewrite rather than trusting this list — it is a point-in-time result.

#### The substitution rule was wrong — found and corrected 2026-09-11

**The rule written above must not be used; the corrected one is in "The
rehearsal" below.** The rehearsal clone was
created and the point-in-time scan re-run across every blob of every ref, as
this document instructs. Scanning for `visor` *preceded by a letter* — the rule
meant to protect `advisory`, `divisor` and `supervisor` — returns this:

| Match | Count | What it actually is |
|---|---|---|
| `mvisor` | 461 | `…;121m` + `visor-cli/src/ui/` — the `m` **terminating an ANSI SGR escape** |
| `supervisor` | 352 | genuinely protected |
| `advisory` | 207 | genuinely protected |
| `nvisor` | 94 | `\n` **as two characters in a JSON string** + `visor` — `"…argo.toml\nvisor…"` |
| `MutationSupervisor` | 86 | genuinely protected |
| `divisor` | 77 | genuinely protected |
| `StartupSupervisor` | 50 | genuinely protected |
| `mvisor_cli__ui__view__tests__palette` | 28 | a **snapshot filename** inside styled output, behind `[0m` |
| `Dvisor` | 2 | `[24D` + `visor` — an ANSI **cursor-back** |
| `bkvisor` | 3 | same class |

So the rule has a false-positive class it was never tested against: **`visor`
preceded by a letter that belongs to an escape sequence or a JSON escape, not to
a word.** Roughly 590 occurrences across styled `.snap` goldens and
`docs/assets/visor-demo.cast` would be *protected* and left as `visor` — and the
exception audit in this document would then correctly flag every one of them as
a miss. The rewrite would fail its own verification.

The earlier note that the pattern should be anchored on "not preceded by a
letter" rather than on a word list was right about the *failure* it was avoiding
and wrong about the *fix*. Anchor on the protected words themselves:

```
replace `visor` unless the match is part of one of:
  advisor advisory advisories advisory_reserve divisor
  supervisor improvisor
checked case-insensitively against the preceding characters,
for each of the three case variants (visor / Visor / VISOR)
```

That is testable, and it must be tested against the three classes above before
the rewrite runs: an SGR-terminated path, a `\n`-escaped path in JSON, and a
`MutationSupervisor`. A rule validated only against a working-copy grep would
look correct and still be wrong here, because **`mvisor` does not occur in the
current tree at all** — it lives in history and in committed goldens.

#### Integration landed — `master` fast-forwarded 2026-09-11

`master` moved `ac588232` → `b8c7f19`, 51 commits, strictly a fast-forward. The
old tip is the rollback point and is preserved in three mirrors.

**What was holding the checkout, and why closing it was safe.** The three
processes were not the user's work: an orphaned tmux test harness on its own
socket, `tmux -L visor-test-51028-21 … VISOR_TEST_API_KEY=test-key
target/debug/visor`, running **3 days 2 hours** with an isolated `HOME` under
`/var/folders/…/T/.tmppgxhbR` and a `visor-exit-status-21` drop file. A leaked
fixture from a tmux integration test that never tore down. `~/dev/visor` was
clean before and after, so it had dirtied nothing; only that socket's server was
closed, and the real `ghostty` and `main` tmux sessions were untouched. Worth
knowing for its own sake: the tmux suites can leak a server, and a leaked one
pins a checkout indefinitely.

#### The delete/add path collision — the mechanism, and the fix

The rewrite renames paths in history. The commits that performed the original
rename recorded each move as a **delete of the old path plus an add of the new
one**. After substitution both sides name the same file, so one commit contains
`D pluto-acp/Cargo.toml` and `A pluto-acp/Cargo.toml` — and the delete wins.

Detected independently from `git diff-tree`, not from the rewrite's own logic:

| Commit | Colliding paths |
|---|---|
| `2fde782da0 refactor(workspace): rename crates and binary to Pluto` | **342** |
| `3657c12e1f feat(rename): rename wire formats, Harbor and delivery files` | 4 |
| `b84ac54f4b feat(theme): add Ember, default to it, and compile the catalog` | 2 |

348 in total. Unfixed, the tip lost **283 of 572 files**. The fix drops a delete
whose destination is also written by the same commit; the surviving add carries
the content:

```python
written = {c.filename for c in commit.file_changes if c.type != b"D"}
commit.file_changes = [
    c for c in commit.file_changes if c.type != b"D" or c.filename not in written
]
```

#### Two independent verification passes — 2026-09-11

Neither reuses the rewrite's commit-edit logic, and neither relies on the tip
alone.

**1. Per-commit tree equivalence (`verify_trees.py`).** For each of the 949
original commits, the expected tree is built from that commit's own *tree
snapshot* — every path, mode and blob transformed directly — and compared
against the mapped rewritten tree. The rewrite instead builds trees from
incremental `file_changes`, so a defect there cannot hide behind a verifier that
repeats it. Blob identity is computed locally (`sha1("blob <len>\0" + data)`),
so git is never asked to confirm its own output.

> **949 commits compared, 0 discrepancies** — no missing path, no extra path, no
> mode difference, no content difference — and **0 within-tree destination
> collisions**.

*Verified to be able to fail.* Re-running the rewrite with the collision fix
removed and re-running the same verifier reports **4853 discrepancies**, against
0 for the fixed run. The check is load-bearing, not decorative.

**2. Worktree equivalence (`verify_worktrees.py`).** Each restored worktree is
compared against an independently transformed copy of its *original* backup:
reconstruct the pre-rewrite dirty worktree (original base + original patch +
original archive), transform it directly, and compare byte for byte against the
restore (mapped base + substituted patch + archive). Working tree, index and
untracked files.

> **All three identical, byte for byte. 0 discrepancies.** 557 / 457 / 507
> files; indexes clean against HEAD with 556 / 457 / 506 entries. The backups
> were only read — their aggregate checksum is unchanged.

**Untracked files are restored verbatim, and that is correct.** The first pass
flagged two, because the verifier's model transformed them. It was the model
that was wrong. `docs/pluto-brand-exploration.html` documents the
`visor` → `pluto` rename, so substituting it yields
`<code>pluto</code> → <code>pluto</code> rename` — exactly the damage the two
exempt rename documents would take. Untracked files are the user's own
uncommitted data, not git history, and they stay as they are. One consequence
to note rather than fix silently: `pty_capture.py` in
`visor-feat-model_persistence` still drives `target/debug/visor` and writes
`$HOME/.visor`, so it is stale after the rename and needs a manual touch-up if
it is still wanted.

#### The rehearsal, repeated against the integrated `master` — 2026-09-11

Re-run from scratch on a disposable mirror of `~/dev/visor` after the
fast-forward: 20 refs, **949** commits, exemption and preserve-scope blob sets
recomputed against that state (14 and 13 blobs).

| Check | Result |
|---|---|
| `master` tip tree unchanged | **PASS** — `01fd3ac4…` before and after |
| Per-commit tree equivalence | **PASS** — 949 compared, 0 discrepancies |
| Paths containing `visor` | **0** |
| Messages containing `visor` | 13, all protected words |
| Both denial roots | **PASS** — 13 `visor` in `sandbox.rs`, pair form intact |
| Every ref maps | **PASS** — 20/20 |
| Stash parents | **PASS** — 2 / 3 / 3 |
| Worktree restores | **PASS** — 0 discrepancies |
| Live state | unchanged — 20 refs, `master b8c7f19`, 3 stashes |

#### The rehearsal — run 2026-09-11, all eight checks pass

Run in a disposable mirror of `integration/pluto-rename-and-security`
(20 refs, 948 commits) with `git-filter-repo` 2.47.0 driven through its library
API. **No live ref, worktree or stash was touched.** The scripts are kept at
`~/dev/pluto-phase-g-backups/2026-09-11/{pluto_rename_filter,run_rewrite}.py`.

**The corrected rule, validated against the corpus rather than proposed.**
Every legitimate word containing `visor` across all 948 commits — blobs *and*
messages — is built on one of four stems:

| Stem | Words found in the corpus |
|---|---|
| `ad` | `advisor`, `advisory`, `advisories`, `advisory_reserve`, `PARTIAL_READ_ADVISORY`, `a_complete_read_carries_no_advisory`, `a_tiny_budget_drops_the_advisory_rather_than_failing` |
| `di` | `divisor` |
| `super` | `supervisor`, `MutationSupervisor`, `StartupSupervisor`, `a_settled_supervisor_hands_out_a_fresh_token` |
| `impro` | `improvisor` |

Thirteen distinct words, nothing else. Every *other* letter prefix in the
corpus — `m` (496), `rgo_bin_exe_` (389), `n` (94), `harbor_` (76), `local`
(38), `build_`, `bk`, `d` and a dozen snake_case fragments — is branding that
must be renamed. A match is protected only when the preceding bytes are one of
the four stems, case-insensitively. Unit-tested at 26 cases including an SGR
terminator, an ANSI cursor op, a JSON `\n`, all thirteen protected words, and
both sides of the pre/post-rename distinction.

**Three defects the rehearsal found, each of which would have damaged the
repository.** This is what the rehearsal is for, and none was visible from a
working-copy grep.

1. **283 files vanished from the tip.** Renaming paths in history collapses the
   rename commit's `D visor-acp/…` and `A pluto-acp/…` onto one name, and the
   delete wins. The fix drops a delete whose path is written by the same
   commit. Caught by check 1; the tip went from 572 files to 289.
2. **The two rename documents were being rewritten.** They must keep naming the
   old identifiers — the exception list says so — but a content rule cannot see
   a path. They are exempted by blob id (13 blobs).
3. **The preserve-list literals over-preserved.** Keyed on "the blob also
   mentions `pluto`", they froze `.visor` in five *other* files —
   `let pluto_home = home.path().join(".visor")` in `bash.rs`, and
   `.visor/config.toml` in four test files — all mid-rename states where
   `.visor` was still the real state root. The literals are now scoped by blob
   id to the 13 blobs that ever lived at the three preserve paths, minus the
   one that also lived at a pre-rename path.

**The eight checks.**

| # | Check | Result |
|---|---|---|
| 1 | Integrated tip tree byte-for-byte unchanged | **PASS** — `dc9b5ffe…` before and after |
| 2 | Exception-aware audit of paths, contents and messages | **PASS** — 0 `visor` in any path; `.visor` survives only in `paths.rs` (4 blobs), `sandbox.rs` (3), `headless.rs` (1); 13 messages match, all protected words |
| 3 | Protected words unchanged | **PASS** — all 13 present, none corrupted |
| 4 | Both denial roots, read and write | **PASS** — `vec![home.join(".pluto"), home.join(".visor")]` intact, 13 `visor` in `sandbox.rs`, both deny blocks iterate `state_roots` |
| 5 | Every retained ref maps | **PASS** — 20/20, each old tip resolves through `commit-map` to the new tip |
| 6 | Stash base/index/untracked parents | **PASS** — parent counts 2/3/3 preserved, 11 commits reachable, both untracked trees intact |
| 7 | Dirty-worktree patches restore against mapped bases | **PASS, with a required change** — see below |
| 8 | No live ref, worktree or stash changed | **PASS** — 20 refs, `master` `ac58823`, stash unchanged, dirty counts 84/16/5 |

On check 3: the raw occurrence counts *drop* (`supervisor` 361→330, `advisory`
197→144) and that is not damage. Blobs that differed only by `visor`/`pluto`
become identical and collapse — 6042 blob objects become 4857. No corrupted
form exists: the only `adpluto`/`Superpluto` hits are the 11+11 inside the
rename documents, which quote the failure mode as prose and are identical
before and after.

**Check 7 needs a step this document did not have.** Translating `head.txt`
through `commit-map` is not sufficient: the saved patches reference
`visor-cli/…` paths that no longer exist, so all three failed to apply with
`No such file or directory`. **The patches must be run through the same
substitution as the history.** With that, all three apply cleanly and restore
84/16/5 changed files, with `docs/pluto-brand-exploration.html` byte-identical.
Add to the restore recipe:

```sh
python3 -c "import sys;sys.path.insert(0,'<scripts>');
from pluto_rename_filter import substitute;
import pathlib;p=pathlib.Path('$dest/unstaged.patch');
p.write_bytes(substitute(p.read_bytes()))"
git -C "$wt" apply "$dest/unstaged.patch"
```

**The rewritten tip builds and passes**, which is the weakest check and is
listed last on purpose: `pluto-engine sandbox` 25+4 passed, `pluto-cli --lib
paths` 8 passed, and `protected_state_roots` was read from the rewritten file
rather than inferred from a test.

**`feat/acp_agents` survives the rewrite** (`739efd33` → `79136636`), so the
deferred port is unaffected.

#### Rehearse in an isolated clone first

Do not run the first attempt against the shared object store. `git clone --mirror` the repository into a scratch directory, rewrite *that*, and run every check below against it. Only when the rehearsal passes unchanged does the real run happen. A worktree-shared object store gives no second chance, and the failure mode above is silent — the rehearsal is where it gets caught.

#### Verification, mechanically and independent of the substitution

The first three checks must not be expressed in terms of the substitution's own rules, or they inherit its bugs.

- **The tip tree must not move at all.** `git diff <pre-rewrite tip> <post-rewrite tip>` is empty, byte for byte. The current tree is already fully renamed, so *any* edit the rewrite makes to it is a defect by definition. This is the load-bearing check and it is worth more than the rest combined: it needs no knowledge of what the substitution intended, and it fails loudly if a preserve-list entry was missed. Run it per ref tip, not only on `master`.
- **The denial names two distinct roots.** In the rewritten tree, `protected_state_roots` returns two entries that are not equal, and one of them ends in `.visor`. Assert this by reading the file, not by running the test — the test is itself rewritable, which is how the defect hides.
- **The suite passes on the rewritten tip**, including `cargo test -p pluto-engine sandbox` and `cargo test -p pluto-cli --lib paths`. This is the weakest of the three and is listed last on purpose: it would go green against the collapsed denial.
- Confirm the commit count per ref is unchanged, and that no ref was dropped.
- The 2026-08-15 rewrite removed three `.env` blobs containing live keys. Verify the run does not resurrect them and that no key material is present afterwards.
- Re-create all 11 other worktrees afterwards; every one points at a SHA that no longer exists.

#### Which commit is which — reconciled 2026-09-11

Three SHAs appear in this document and they are not interchangeable.

| Full SHA | What it is |
|---|---|
| `ac588232f8c63db77e8f88993fa99bc6d5f4379b` | `master` **before** the integration. The rollback point for the *fast-forward*, not for the rewrite. |
| `b8c7f19e0c65c3b08721deec4e399bba93dda368` | `master` at the moment of the fast-forward, and the state the **first** rehearsal ran against. 949 commits. |
| `caf546df776580cef79fb70ef5d1a8d8b655a08f` | one docs-only commit on top of it — the write-up of that rehearsal — which moved `master` *after* the rehearsal had run. |

The mismatch was real: the backup was refreshed to `caf546d` while the recovery
instructions still named `b8c7f19`, so the recovery target was one commit
stale. `b8c7f19` is an ancestor of `caf546d` and the only difference is this
file, but "the backup and the rehearsal describe the same state" has to be true
by verification, not by argument. Both were re-taken against the frozen SHA
named in the approval request, and that SHA — not `b8c7f19` — is the rollback
target.

The general rule this exposes: **committing to `master` invalidates the
rehearsal.** The evidence is only about the exact commit it ran against.

#### The proposed live-rewrite procedure — awaiting approval

Three things are being changed and they are **not** the same operation. Keeping
them apart is what makes the recovery procedure work.

| | What moves | How it is undone |
|---|---|---|
| **A. Git history** | every commit on all 20 refs | restore refs from the mirror |
| **B. Worktree files** | **13** checkouts, 3 of them dirty | re-create from the mapped commit, re-apply patches |
| **C. The stash stack** | `refs/stash` and its reflog | rebuild from the stack manifest |

**The 13 worktrees, every one accounted for.** Earlier text said 12; that
predates `pluto-integration`, which the integration created. All 13 have their
HEAD invalidated by the rewrite and all 13 must be re-created.

| # | Worktree | Branch | Dirty | After the rewrite |
|---|---|---|---|---|
| 1 | `~/dev/visor` | `master` | 0 | re-create — this is the main checkout |
| 2 | `pluto-integration` | `integration/pluto-rename-and-security` | 0 | re-create; the branch is retained, merged into `master` |
| 3 | `visor-feat-header_redesign` | `feat/header_redesign` | 0 | re-create |
| 4 | `visor-feat-header_redesign_kimi` | `feat/header_redesign_kimi` | **84** | re-create **+ restore patches** |
| 5 | `visor-feat-slash_new` | `feat/slash_new` | **16** | re-create **+ restore patches** |
| 6 | `visor-feat-model_persistence` | `feat/model_persistence` | **5** | re-create **+ restore patches** |
| 7 | `visor-feat-acp_agents` | `feat/acp_agents` | 0 | re-create; port still deferred |
| 8 | `visor-feat-models_sync` | `feat/models_sync` | 0 | re-create |
| 9 | `visor-feat-themes_revamp` | `feat/themes_revamp` | 0 | re-create |
| 10 | `visor-feat-themes_v2` | `feat/themes_v2` | 0 | re-create |
| 11 | `visor-ref-review_1` | `ref/review_1` | 0 | re-create |
| 12 | `visor-ref-screen` | `ref/screen` | 0 | re-create |
| 13 | `visor-review_overall` | `review_overall` | 0 | re-create |

Ten are clean and need only `git worktree add "$wt" "$new"`. Three need the
restore below. The directory names keep the old spelling; renaming them is
cosmetic and is not part of this rewrite.

**A — history.** One command against the live repository, after the
preconditions:

```sh
cd ~/dev/visor
python3 ~/dev/pluto-phase-g-backups/2026-09-11-final/run_rewrite.py
```

`git-filter-repo` rewrites all 20 refs in place and writes
`.git/filter-repo/commit-map`. **That file is the only thing that makes B and C
possible; copy it out of the repository before anything else touches it.**

Then re-run both verifiers before trusting the result:

```sh
python3 ~/dev/pluto-phase-g-backups/2026-09-11-final/verify_trees.py
python3 ~/dev/pluto-phase-g-backups/2026-09-11-final/verify_worktrees.py
```

**B — worktree files.** A rewrite does not touch a working tree; it invalidates
the commit each worktree's HEAD names. Every one of the 12 must be re-created
against its mapped commit. For the three dirty ones the order matters, and the
patch substitution is **not optional** — without it all three fail to apply:

```sh
new=$(awk -v o="$(cat "$dest/head.txt")" '$1==o {print $2}' commit-map)
git worktree add "$wt" "$new"
python3 - "$dest/unstaged.patch" <<'EOF'
import sys, pathlib
sys.path.insert(0, "/Users/devajitasem/dev/pluto-phase-g-backups/2026-09-11-final")
from pluto_rename_filter import substitute
p = pathlib.Path(sys.argv[1]); p.write_bytes(substitute(p.read_bytes()))
EOF
git -C "$wt" apply "$dest/unstaged.patch"
tar -C "$wt" -xzf "$dest/untracked.tar.gz"     # verbatim, never substituted
```

The nine clean worktrees need only `git worktree add "$wt" "$new"`.

**C — the stash stack.**

> **Corrected 2026-09-11 by the actual run. The prediction below was wrong.**
> `git-filter-repo` printed `Rewrote the stash` and **carried the whole reflog**:
> all three entries survived automatically, in their original order, with their
> original messages, parent counts preserved at 2 / 3 / 3, and both untracked
> trees intact. Each entry matches its rewritten `preserve/*` ref exactly.
>
> | Slot | Rewritten commit | Message |
> |---|---|---|
> | `stash@{0}` | `80738c350e` | `WIP on master: 0f9382f fix(cli): preserve multiline terminal pastes` |
> | `stash@{1}` | `86596351f6` | `On master: effort-command WIP + research plan (stashed for permission_rule_grants merge)` |
> | `stash@{2}` | `874a01f34d` | `On master: WIP /resume overlay (stashed to merge feat/resume)` |
>
> **No reconstruction was performed, because none was necessary.** The
> `git stash store` sequence below was not run. It is kept as the recovery path
> if a future rewrite — a different tool, a different version — does drop the
> reflog, and the `preserve/*` branches plus the manifest remain the durable
> backstop that made the risk survivable either way. The lesson is narrow:
> preparing for the loss was right, and asserting the loss as fact was not.

The prediction, as written before the run: `git-filter-repo` rewrites the commit
`refs/stash` points at, but **the stash reflog is not carried**, and `stash@{1}`
and `stash@{2}` live only in that reflog, so the stack would hold one entry
rather than three.

The three `preserve/*` branches keep the stash **commits** alive. They do
**not** by themselves preserve the stack's order, its reflog messages, or which
parent was the index and which the untracked tree. Those are recorded
externally in
`~/dev/pluto-phase-g-backups/2026-09-11-final/stash-stack-manifest.txt`, which
holds, for all three entries: slot order as `git stash list` printed it, the
full 40-character commit id, the exact reflog message, the owning `preserve/*`
branch, every parent with its role, and the untracked file lists. That file is
what a rebuild reads; the branches alone are not sufficient.

Rebuild pushes oldest first, so the stack comes back in its original order:

```sh
git stash store -m "On master: WIP /resume overlay (stashed to merge feat/resume)" \
  "$(git rev-parse refs/heads/preserve/stash-resume-overlay-2026-08-15)"
git stash store -m "On master: effort-command WIP + research plan (stashed for permission_rule_grants merge)" \
  "$(git rev-parse refs/heads/preserve/stash-effort-command-2026-08-17)"
git stash store -m "WIP on master: 0f9382f fix(cli): preserve multiline terminal pastes" \
  "$(git rev-parse refs/heads/preserve/stash-effort-command-2026-08-18)"
```

After the rewrite those `rev-parse` calls resolve to the **rewritten** stash
commits, which is what completing the rewrite wants. For a rollback the
manifest's original ids are used verbatim instead — see below.

#### Recovery — two different destinations

These are not the same operation and must not share a checklist. **Completing**
moves everything forward onto rewritten history. **Rolling back** puts
everything back exactly as it was before the rewrite.

##### Completing the rewrite

| Layer | Source | Detail |
|---|---|---|
| History | the rewrite itself | 20 refs rewritten in place |
| Worktrees | **mapped** HEADs | `new=$(awk -v o=$(cat head.txt) '$1==o{print $2}' commit-map)` |
| Tracked changes | **transformed** patches | `unstaged.patch` and `staged.patch` through `substitute()`; without this all three fail to apply |
| Untracked files | **verbatim** | extract the archive unchanged; never substituted |
| Stash stack | rewritten commits | `git stash store` in the manifest's reverse order |

##### Rolling back

| Layer | Source | Detail |
|---|---|---|
| History | `2026-09-11-final/repo-mirror.git` | restore all 20 refs, `master` returns to the frozen SHA |
| Worktrees | **original** HEADs | `head.txt` verbatim — no `commit-map`, it describes a history you are discarding |
| Tracked changes | **original** patches | `staged.patch` and `unstaged.patch` unmodified; apply the staged one with `git apply --index` |
| Untracked files | **verbatim** | the same archives; identical either way |
| Stash stack | the manifest's **original** ids | three entries, oldest first, using the 40-character ids recorded there rather than `rev-parse` |

> **Corrected 2026-09-11. The command previously given here does not work.**
> It fetched straight into `refs/heads/*`, and git refuses that for any branch
> checked out in a worktree:
>
> ```
> fatal: refusing to fetch into branch 'refs/heads/master' checked out at ...
> ```
>
> With 13 worktrees almost every branch here is checked out somewhere, so the
> rollback would have failed at its first step — in the one situation where it
> matters. Reproduced, then fixed and tested end to end in a disposable clone.

Use `rollback.sh`, which stages the refs first and moves them with
`update-ref` — which has no checked-out restriction — then resets each
worktree, because restoring a ref is not the same as restoring the files that
ref describes:

```sh
cd ~/dev/visor
B=~/dev/pluto-phase-g-backups/2026-09-11-final
bash $B/rollback.sh $B/repo-mirror.git 3f33bd2fabac68e1a2c5fb5ef9a2c2de3b1bd728          # dry run
bash $B/rollback.sh $B/repo-mirror.git 3f33bd2fabac68e1a2c5fb5ef9a2c2de3b1bd728 --apply
```

It refuses to run if the mirror's `master` is not the SHA passed in, **refuses
while any git operation is in progress**, takes and verifies a safety backup of
the current state before touching anything, stages under `refs/rollback/`, moves
`refs/heads/*`, `refs/original/*` and `refs/stash`, resets and cleans every
registered worktree (`clean -fd`, never `-x`, so ignored build output survives),
restores the dirty worktrees from the **original** patches, rebuilds the stash
stack from the manifest's **original** ids, removes the staging namespace, and
verifies all of it.

**Five false-success defects were found and fixed in this script, four of them
by testing it rather than reading it.** Each is now a regression case:

1. *The documented `git fetch` could not work at all* — git refuses to fetch
   into a branch checked out in a worktree, and here almost every branch is.
2. *`--dry-run` was not read-only*: it fetched into the staging namespace before
   announcing itself as a dry run.
3. *The safety-backup check was too weak*: it only complained when **both**
   patches were empty, so a lost unstaged patch passed while the staged one
   still had content — and `reset --hard` then destroyed those edits.
4. *A stale `index.lock` produced a clean false success.* `reset --hard` failed,
   the ref had moved, the files had not, and the script printed `ROLLBACK OK`
   over a wrong working tree. Two causes: no exit status was checked, and
   verification covered only the worktrees named in the dirty-worktree backup,
   so an **originally clean** checkout could be left wrong and never looked at.
5. *Loop variables were being lost.* `| while read` runs in a subshell, so
   failure flags set inside never reached the verdict. Failures now append to a
   single log file.

The script now rejects locks and interrupted operations up front, records the
exit status of every reset, clean, ref update, patch application, archive
extraction and stash store, verifies **HEAD, index and file contents for every
worktree** — clean ones against `HEAD`, restored ones against their backup's
exact patch bytes — and prints `ROLLBACK OK` only when the failure log is empty.
Otherwise `PARTIAL RECOVERY`, listing each problem.

**`rollback-regression-test.sh` is retained beside it** and builds its own
disposable repositories — dirty tracked files, staged changes, unique untracked
files, a linked worktree, three stash entries. Five cases: dry-run changes
nothing; a clean run reaches `ROLLBACK OK`; a stale `index.lock` is refused
before any mutation; a neutered reset is caught by verification and named
against the *clean* worktree; and an unverifiable safety backup is refused.

> **12 checks pass against the current script.** Run against the previous
> version the same fixture fails 5, including `master moved despite the lock`
> and `files changed despite the lock` — so the fixture demonstrably catches the
> reproduced defect rather than merely passing.

Expect 20 refs and `master` back at the frozen SHA named in the approval
request. A rewrite interrupted part-way is recovered the same way; the mirror is
a complete repository, so if anything about the in-place one is doubtful, clone
the mirror to a fresh path and move the old directory aside rather than
repairing it.

**What recovery cannot restore.** The live stash *reflog*, if it is lost before
the `preserve/*` refs and the manifest are confirmed present. The preflight
checks both. Keep `~/dev/pluto-phase-g-backups/2026-09-11-final/` until the
rewrite is accepted.

#### Preflight — repository-wide, immediately before execution

`2026-09-11-final/preflight.sh <frozen-master-sha>` is read-only and terminates
nothing. It checks the frozen master still matches, 20 refs, a three-entry stash
stack in order, all three `preserve/*` refs resolving, and then **every
worktree** — not just the main checkout — for existence, branch, HEAD, dirty
count and an in-progress operation (`index.lock`, `MERGE_HEAD`, `REBASE_HEAD`,
`CHERRY_PICK_HEAD`, `BISECT_LOG`). It lists any process holding a worktree and
any leaked `visor-test` tmux socket.

**Any difference from the frozen inventory invalidates the rehearsal evidence
and this approval.** The response is to re-freeze, re-backup and re-rehearse —
not to proceed and hope.

#### The exception audit after the rewrite

Scan every blob of every commit of every ref for `visor`, case-insensitively. Permitted survivors, and nothing else:

1. The preserve list above, in the commits that introduced it (Phase C onward).
2. The protected-word family — `advisory`, `advisories`, `advisory_reserve`, `divisor`, `supervisor` and friends — anywhere.
3. The two rename documents, `PLUTO_RENAME_HANDOFF.md` and `pluto-brand-ideas.md`, which describe the rename and must keep naming the old identifiers.

`github.com/dragfire/visor` is **not** on this list any more: the hosted repository was deleted on 2026-09-10 and those URLs were renamed to `/pluto` in Phase E. A surviving hit of that form is a miss, not an exception.

The rewrite does not address the unrotated provider keys recorded in the leaked-keys note. Those were exposed in readable git objects before the 2026-08-15 purge, and rotation remains the only fix.

#### Phase G — executed and verified, 2026-09-11

`master` `3f33bd2fabac68e1a2c5fb5ef9a2c2de3b1bd728` →
`f024a17623efa832a263e9c75c903355c9d02ba8`. 951 commits, 20 refs retained and
mapped, none deleted. Results are in the Status block at the top of this
document.

Two things the live run hit that no rehearsal could, both recorded because the
next person will hit them too:

1. **`git-filter-repo` prompts on `already_ran`, and `--force` does not
   suppress it.** The live repository carried `.git/filter-repo/` from the
   2026-09-04 rewrite; `git clone --mirror` does not copy that directory, so
   every rehearsal ran without it. The first attempt blocked for ten minutes on
   `Treat this run as a continuation of filtering in the previous run (Y/N)?`
   with the prompt stuck in an unflushed buffer — 0.03 s of CPU, no children, no
   output. Resolved by backing the directory up with timestamps preserved and
   renaming it to `.git/filter-repo.prior-2026-09-04`, reproduced and verified
   in a disposable clone first. Note for a repro: plain `cp -R` resets the mtime
   and the prompt will not fire; `cp -Rp` is required.
2. **Sequencing matters more than it looks.** The first attempt chained the
   rewrite and the commit-map copy without a failure gate, so killing the
   stalled rewrite let the shell carry on and copy the *previous* run's
   497-entry map into the backup as though it were this run's. A stale map
   presented as current is worse than none: every later restore would translate
   HEADs through it. `execute.sh` now fails fast and copies the map only after
   validating that all 951 frozen commits are mapped, none maps to zeros, and
   the frozen master maps to the live master.

**Where everything is.** `~/dev/pluto-phase-g-backups/2026-09-11-final/`:

| Path | What |
|---|---|
| `repo-mirror.git` | Mirror at frozen `3f33bd2…` — 20 refs, 3 stashes, fsck clean, not hardlinked. The rollback source. |
| `commit-map-20260911-185123/commit-map` | The validated map, 952 entries, sha256 `cf36827077b6cc225c85009b5270b8705192b586f2b0c725a8f0828f61932b24` |
| `prior-filter-repo-state-2026-09-04/` | The 2026-09-04 filter-repo state, timestamps preserved. Also still in the repo at `.git/filter-repo.prior-2026-09-04`. |
| `stash-stack-manifest.txt` | Order, full ids, messages, parent roles, untracked listings |
| `worktrees/` | Per dirty worktree: head, status, `--binary` patches, untracked archive |
| `stash-0/` | `stash@{0}` patches and base tree |
| `run_rewrite.py`, `pluto_rename_filter.py` | The substitution and its driver |
| `verify_trees.py`, `verify_worktrees.py` | The two independent verifiers |
| `preflight.sh`, `occupancy.py`, `execute.sh` | Preflight and the gated wrapper |
| `rollback.sh` | The tested rollback |
| `rollback-regression-test.sh` | Its regression fixture — disposable repos, retained for reruns |
| `blob-sets-<timestamp>/` | The exemption and preserve blob id sets a run actually used |

> **Corrected 2026-09-11: the saved tools were not self-contained.** All three
> Python scripts pointed at the agent session's temporary scratch directory, and
> two of them read `doc_blobs.txt` and `preserve_scope.txt` from there — files
> that were never copied into the backup. `verify_trees.py` also defaulted to the
> rehearsal repositories rather than requiring the real ones. A backup whose
> tooling cannot run from the backup is not a backup of the tooling.
>
> All three now resolve their imports relative to their own directory, take the
> repositories as explicit arguments, and **derive** the blob sets from the
> BEFORE repository instead of reading them from anywhere:
>
> ```sh
> B=~/dev/pluto-phase-g-backups/2026-09-11-final
> python3 $B/verify_trees.py     --before $B/repo-mirror.git --after ~/dev/visor/.git \
>                                --commit-map $B/commit-map-20260911-185123/commit-map
> python3 $B/verify_worktrees.py --before $B/repo-mirror.git --after ~/dev/visor/.git \
>                                --commit-map $B/commit-map-20260911-185123/commit-map
> cd <repo> && python3 $B/run_rewrite.py      # derives its own blob sets, records them
> ```
>
> Re-verified after the change: `verify_trees.py` reports 951 compared / 0
> discrepancies, `verify_worktrees.py` 0 discrepancies across all three
> worktrees, and `run_rewrite.py` re-run on a disposable copy of the frozen
> mirror reproduces `f024a176…` exactly — so the substitution is deterministic
> and the tooling is genuinely replayable from the backup alone.

Keep this directory until the rewrite is accepted in practice. Rolling back is
still the mirror, not `--rollback`.

#### Follow-ups — separate work, deliberately not done here

1. **Stale tmux test sockets.** 2556 `pluto-test-*` / `visor-test-*` sockets in
   `/tmp/tmux-501`, 0 with a live server. Harmless as files, but one *live*
   leaked server pinned the main checkout for three days and blocked the
   fast-forward until it was closed, so the leak is worth fixing at the source
   in the tmux test harness — the teardown does not always kill its server.
   Nothing was cleaned up.
2. **`pty_capture.py`** in the `feat/model_persistence` worktree, untracked and
   therefore restored verbatim by design. It still drives `target/debug/visor`
   and writes `$HOME/.visor`, so it is stale after the rename. Transforming it
   was deliberately *not* done: untracked files are the user's own data, and the
   same rule protects `docs/pluto-brand-exploration.html`, which documents the
   rename and would read `pluto → pluto` if substituted.
3. **The `feat/acp_agents` port.** 20 unique commits — an external-agent ACP
   client driver, activity-rail routing, agent-published usage/modes/commands,
   agent-owned model selection — still unmerged and still deferred. The branch
   survived the rewrite (`739efd33` → `79136636`). Merging it is not viable: its
   base predates the Screen decomposition, giving 213 conflicts against plain
   `master` before the rename adds more. Port the commits forward deliberately,
   renaming `visor-acp-client` to `pluto-acp-client` as part of that work.

## 7. Acceptance tests

| Boundary | Required evidence |
|---|---|
| Fresh install | `pluto --version` identifies Pluto; fresh isolated home creates only the new root; default header uses Ember; provider setup/model choice persist to a second process |
| Upgrade from Visor | Seed a complete `~/.visor` (config, credential sentinel, model cache, agents, preferences, real SQLite session), start Pluto: it onboards as a first run, creates `~/.pluto`, and restores no history. Assert the legacy tree is byte-identical afterwards, and that no legacy path was opened — a passing "history is empty" alone is also satisfied by a broken reader |
| Root failures | `~/.pluto` absent, empty, inaccessible, root-is-file, malformed DB/config; the error names the resolved path, and a populated `~/.visor` beside it never rescues or masks the failure |
| Concurrent launch | Two processes racing a first run cannot clobber the first-created config; test through the startup/writer boundary |
| Explicit state | Headless `--state-dir` uses `pluto.db`; with a `visor.db` present in that directory it stays unopened; `mock-llm --db` honors its explicit file |
| Credentials | Confined shell cannot read either root, including symlink cases; same run proves workspace read succeeds and sentinel is absent from stdout, JSONL, logs and tool env. Cover `~/.visor` explicitly — it is the root nothing else in the system touches, so only this test holds the denial in place |
| Env names | `PLUTO_*` honored; the corresponding `VISOR_*` set alone changes nothing observable (assert against the behavior, not just the parsed value); invalid/empty input fails its own validation; partial release pairs rejected; custom provider API-key env still honored and hidden |
| Headless | Real mock HTTP/model/tool run emits `pluto.events/v2` records with `pluto_version`, validated against the renamed schema document; no `visor` key or value survives in the emitted JSON; no banner/notice contaminates JSON stdout |
| ACP | Initialize advertises `pluto`; protocol version/capabilities unchanged; session create/prompt/resume/approval still work; stdio remains protocol-only |
| Header | 4×38 exact logo; centered `>_`; 116 cols reference; threshold neighbors, 80/68/56/44/32/20 and tiny widths; long Unicode workspace/model; unavailable model; Unicode/ASCII, dark/light/custom/monochrome |
| Terminal lifecycle | One root header before restored history; model changes append compact updates; typing/theme/resize do not duplicate it or leak live rows into scrollback; composer remains usable |
| Theme delivery | Ember available in staged install outside repo; custom theme still wins; an invalid theme — configured name, configured file or `--theme-file` — warns visibly and starts on the default, while `--theme-file`'s own argument validation still aborts; studio/catalog role parity and contrast pass |
| Packaging | Manifest metadata correct; all targets compile; the installed `pluto` runs and no `visor` executable is produced; both platform archive names/members/checksums agree |
| Harbor | `harbor_pluto` imports resolve and `harbor_visor` raises `ModuleNotFoundError`; actual new binary passes the mock gate; JSONL-to-ATIF conversion runs on freshly emitted `pluto.events/v2` records and produces valid ATIF carrying `pluto.evaluation/v1` |

Tests must drive the boundary they claim: startup/restart for persistence, actual process/stdout for protocol purity, actual sandbox command with a successful control for credential isolation, actual terminal for reflow. For any bug discovered/fixed, follow the repository's mutation rule: reintroduce it and confirm the test fails, then restore; include a mutation drawn from loop/comparison/slice code, not only known failure examples. Do not regenerate historical fixtures to make a compatibility failure disappear.

## 8. Required gates after the rename

Run the renamed commands; retain output for failures. `cargo xtask deep` covers the documented package gates after selectors are updated, but explicitly run workspace tests too. Do not merge via `cargo xtask merge` as part of implementation validation.

```sh
cargo fmt --check
cargo test --workspace --locked
cargo xtask deep
```

Verify the gate still includes these obligations (run missing ones directly):

```sh
cargo test -p pluto-cli --locked
cargo test -p pluto-tui --all-features --all-targets --locked
cargo check -p pluto-cli --all-targets --features bench --locked
cargo check -p pluto-tui --all-targets --locked
cargo clippy -p pluto-cli --all-targets --features bench --locked -- -D warnings
cargo clippy -p pluto-tui --all-targets --locked -- -D warnings
PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants --locked
cargo test -p pluto-cli --test mock_headless --locked
cargo test -p pluto-cli --test tmux_interrupts --locked -- --nocapture
cargo test -p pluto-cli --test tmux_resize_reflow --locked -- --nocapture
rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src
```

The final `rg` must produce no matches. Test harnesses must not silently skip because they still search for `visor` artifacts. Missing tmux is a local documented skip but a CI failure. Exercise sandbox behavior on macOS and Linux; generated Linux argv alone is not evidence that bubblewrap ran.

From `integrations/harbor`:

```sh
uv sync --extra dev
uv run pytest
uv run ruff check .
uv run ruff format --check .
uv run mypy src tests mock_openai
uv run python mock_openai/build_local.py
uv run python mock_openai/run_gate.py --local-binary artifacts/pluto
```

Run `python3 scripts/theme_contrast.py` using its existing supported interface after reviewing it. Inspect actual binary installation outside the checkout and local release packaging; the published-release Harbor gate waits for a real immutable Pluto artifact and hash. Do not substitute an invented release URL or pay a provider to satisfy a local rename gate.

Final audit:

```sh
rg -n --hidden -i 'visor' --glob '!.git/**' --glob '!target/**'
rg --files --hidden --glob '!.git/**' --glob '!target/**' | rg -i 'visor'
```

With wire formats renamed too, the exception list is now very short. Classify each surviving hit into exactly one of: the sandbox denial of the legacy credential root and the tests covering it; committed run records that document runs which actually happened under the old name; and third-party strings the product does not own. Everything else is a miss. In particular "kept for old users" and "retained protocol identifier" are no longer valid categories — both were removed by the clean break — so a hit justified that way is a miss, not an exception. The exception table in the PR should fit in a handful of rows; if it does not, the rename is incomplete. Check new links and runtime include paths. Keep a concise exception table in the implementation PR.

## 9. Planning validation

This handoff was grounded in local manifests, startup/path code, header producer/renderer, theme catalog, sandbox implementation, headless schemas, ACP identity, Harbor adapter, release workflow, xtask and scoped gate instructions. No production behavior changed during planning. Rust workspace, terminal, sandbox, packaging and Harbor gates were not run for this documentation/preview-label update; they are implementation requirements above.
