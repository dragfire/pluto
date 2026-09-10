# Visor → Pluto implementation handoff

## Status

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
| Themes | `pluto-cli/src/theme.rs`, `src/config.rs`, `runtime/bootstrap.rs`; `pluto-tui/src/theme.rs`; `themes/*.json` | Add Ember, app default selection, theme registry/studio parity and contrast verification |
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

### Phase F — Review and handoff — **implementation and code gates complete; packaging and container validation pending**

Marked "done" on 2026-09-10, which overstated it: the rename, the audit, the staged install and every gate that runs on this machine are finished, but release packaging had been read rather than executed and the Docker-dependent Harbor gates had not run. The outstanding items are listed at the end of this section and Phase F is not closed until they are struck off.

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
3. `themes/` was not in the build context. This one **is** new: Phase D compiles the bundled palettes in with `include_str!`, so the container build now needs that directory.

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

#### Proposed sandbox configuration — awaiting approval, not applied

The namespace error alone did not establish what is required, so each control was tested separately against a throwaway `ubuntu:24.04` + `bubblewrap` image running `bwrap --ro-bind / / --dev /dev --die-with-parent`:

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

**Minimum change, for approval:**

```
--cap-add SYS_ADMIN
--security-opt seccomp=<docker default profile + {"names":["pivot_root"],"action":"SCMP_ACT_ALLOW"}>
```

**Security impact.** `CAP_SYS_ADMIN` is the broadest capability Linux has — mount, `setns`, and much else — so a compromised task container gains substantially more than the default. Allowing `pivot_root` on top of the default profile is comparatively narrow. This is still materially less than `--privileged`, which additionally grants every other capability, exposes host devices, and disables AppArmor and the seccomp profile wholesale. Note the exposure is bounded by what the container already is: a disposable, network-restricted task environment holding a mock credential, not a production host.

**Alternatives, in order of decreasing confinement:**

1. **Configure an external sandbox runner** for the task instead of relying on bubblewrap. The engine prefers a configured runner over any built-in (`SandboxBackend::External` wins outright), so a runner that is a no-op inside an already-isolated container would let the scenario run with no capability changes at all. This is the narrowest option and the one I would investigate first.
2. The `--cap-add SYS_ADMIN` + targeted-seccomp pair above.
3. Run the scenario with `--yolo` so host execution is auto-approved. **Not recommended:** it makes `bash` run unconfined, so the run would no longer demonstrate the confinement the credential check exists to prove.
4. Accept that this scenario cannot verify credential isolation in-container, and cover it only by the macOS Seatbelt tests in `pluto-engine`. This loses the Linux side entirely, which is the platform that ships.

**The strict credential check is preserved and strengthened either way.** `run_gate.py` now requires *both* halves of the scripted verification command in the same run: `result-ok`, proving the sandboxed Bash could read the workspace file the scenario wrote, and `credential-unavailable`, proving `MOCK_OPENAI_API_KEY` was absent from its environment. The control matters — `credential-unavailable` on its own is equally satisfied by a Bash that never ran, which is precisely the state the gate is in today.

#### Reward is not gate success

Worth separating, because they have disagreed at every step: Harbor's verifier awarded `reward = 1.0` on runs where two tool calls **errored** — the `line_count` rejection, and both denied `bash` calls. The task's own `test.sh` checks the workspace end state, which the `write_file`/`edit_file` chain reaches regardless. Only the strict gate inspects the event log for what actually happened. Treat `reward = 1.0` as "the files ended up right", not "the agent did the work".

What the run does prove: the renamed binary builds for musl, installs into the container, launches under Harbor, completes the scripted tool loop, emits `pluto.events/v2` records carrying `pluto_version` into `agent/pluto-events.jsonl`, keeps state in `agent/state/pluto.db`, and satisfies the task verifier.

**Still pending — Phase F is not complete.** It closes only when these pass, or when the user approves a scoped exception in writing:

- [ ] **The strict mock-model gate.** One blocker remains: both `bash` calls are denied because the task container has no usable sandbox. Awaiting a decision on the proposed configuration above. Everything else in the gate now passes — the registry contract, the `read_file` call, all six turns, the token accounting.
- [ ] **The published-release Harbor gate**, which needs a real immutable artifact and hash. Nothing has been released, and nothing should be published to satisfy a local gate.
- [ ] **Linux packaging.** Only the macOS ARM64 half of `release.yml` was executed end to end; the `x86_64-unknown-linux-musl` half was exercised only indirectly, through the Harbor container build.

### Phase F — original scope

1. Run all applicable gates below. Review remaining `visor` occurrences against the exception list; zero grep matches is not the goal.
2. Verify a staged install outside the checkout with isolated state; inspect archive listings/checksums and run the installed `pluto`.
3. Capture the actual 116-column Ember dark header and narrow/light variants. Compare them directly to the locked preview; do not accept goldens blindly.
4. Report implementation, upgrade behavior, test evidence, exact failures/skipped gates, residual legacy names and external release tasks. The release notes must say in plain words that this version does not read `~/.visor` and that users re-onboard. Use scoped conventional commits with concise durable-context bullets. Move this plan to `done/` only when implementation is shipped.

### Phase G — History rewrite

Decided 2026-09-10: the user is the only user, nothing is published, and `visor` must not appear even in `git log`. A full content rewrite of all history was chosen over a message-only pass, because message-only leaves `pluto-cli/` paths and code in every historical diff and blame.

**This phase runs exactly once, last, after Phases B–F are merged and green.** Rewriting before the rename lands means rewriting twice, and the second pass has to redo the first.

Preconditions, all of them:

1. **The user has explicitly decided each branch and worktree.** Phase G stays blocked until then. See the inventory and decision table below: a rewrite changes all **930** commits across **16** refs — 14 heads plus `refs/stash` and a leftover `refs/original/` namespace — and invalidates the HEAD of all **12** worktrees.
2. No other session is working in this repository. The worktrees share one object store and one stash stack.
3. A fresh mirror backup is taken and its path recorded in the PR. This is separate from the 2026-08-15 backups.
4. `~/dev/visor-history-rewrite/preserved/` is not touched, moved, or cleaned. It is the only copy of three stashes, five dropped branch commits, and the `feat/slash_export` uncommitted work, whose base commit no longer exists in the repo. `--rollback` does not restore any of it.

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

**`feat/themes_revamp` is not a parallel Ember; it is a different theme architecture.** Its `feat(theme): replace eight bundled palettes with three modes and eleven roles` deletes every `themes/*.json`, deletes both studios, and rewrites `scripts/theme_contrast.py`; `Add ember` then adds `EmberDark`/`Ember` as Rust enum variants under an elevation model, with values (`#1E1E2E`, `#1A190B`) that are not Ember's published palette. Phase D shipped the opposite: Ember as two nine-role JSON assets in the existing catalog, values verified against upstream, contrast-checked, with the studios kept because `pluto-tui`'s tests read them. The two cannot both be true. Merging this branch would delete files the current test suite depends on. It needs a design decision, not a merge.

**Master's one extra commit collides with this branch head-on.** `ac588232f fix(theme): fall back gracefully on invalid startup themes` rewrites `resolve_initial_theme` in `bootstrap.rs` — the same function Phase D changed — and the two are semantically opposed:

| | master `ac588232f` | this branch |
|---|---|---|
| Signature | `Result<(Theme, ThemeSelection, Option<String>)>` | `Result<(Theme, ThemeSelection)>` |
| Unresolvable configured theme | warns, falls back, surfaces `⚠ …; using kanagawa-wave.` | typed error |
| Invalid `--theme-file` | falls back | error with context |
| Which selection degrades | all of them | only the default |

Master also adds five lines in `event_loop.rs` to display that warning and a 41-line tmux test asserting the graceful path.

**Behaviour, case by case — the two implementations agree on only one of three:**

| Startup condition | master `ac588232f` | this branch |
|---|---|---|
| `[theme] name = "nope"` — a configured name that does not resolve | Warns, falls back to `kanagawa-wave`, shows `⚠ …; using kanagawa-wave.` Session starts. | **Typed error**, `configured theme name is unavailable`. Session does not start. |
| `--theme-file /nope.json` — an explicit file that does not load | Warns, falls back the same way. Session starts. | **Typed error** with context, `failed to load theme file …`. Session does not start. |
| The default theme is unavailable (catalog empty) | Warns, falls back to `kanagawa-wave`; if that also fails, hard-coded `Theme::dark()` | Same |

**Recommended policy: master's.** A theme is cosmetic, and refusing to start over one is disproportionate to the harm — especially for `[theme] name`, which a user may have typed months ago and forgotten. AGENTS.md's rule is that a fallback must never be *silent*, not that it must be fatal, and master's visible `⚠` banner plus the `tracing::warn!` satisfies it. It is also the newer, deliberate change and it already carries a real-terminal test. The failure is close to unreachable now in any case: since Phase D the catalog is compiled in, so `ember-dark` resolves without touching the filesystem.

Two things must carry over from this branch when the conflict is resolved:

1. "Is this the default?" must key off `ThemeConfig::default_name()`, not the hardcoded `"dark"` / `"kanagawa-wave"` alias, which no longer names the default.
2. The fallback target should be reconsidered: falling back to `kanagawa-wave` when `ember-dark` is what failed is reasonable *because it is a different theme*, but that is now a deliberate choice rather than "fall back to the default".

**Tests each choice requires.** Taking master's policy: keep its tmux test; update `the_default_theme_uses_the_hard_coded_startup_fallback_without_bundled_assets` for the 3-tuple signature; **delete** this branch's assertion that an explicitly configured unknown theme is an error, and add one that it warns and starts; keep `the_shipped_catalog_resolves_the_default_to_ember_dark`. Taking this branch's policy instead: master's tmux test must be deleted or inverted, and a test is needed that a bad `--theme-file` aborts before the terminal is set up — which is the failure mode `runtime/onboarding.rs` documents as the worst one, since the form that fixes the problem cannot be reached from the failure that requires it.

**This decision is pending and is not resolved here.** Merging master into this branch will conflict on the return type; do not let a conflict resolution pick a policy by accident.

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

Each is textually distinct from the historical production use of `.visor` — the pair forms carry `.pluto` beside them, and `roots`, `/Users/tester` and the `paths::tests` body did not exist before the rename — so protecting these exact strings does not accidentally preserve old commits where `.visor` was the real state root and *must* become `.pluto`.

Rewrite rules:

- All refs, including `backup/pre-msg-rewrite`. A ref left out is a ref that still has the old name.
- Rename paths `visor-{cli,engine,acp,tui}/` to `pluto-*/` throughout history, and the snapshot files carrying the `visor_cli__` prefix.
- Replace text in blobs and messages case-wise: `visor`→`pluto`, `Visor`→`Pluto`, `VISOR`→`PLUTO`, **except** the preserve list above and the protected-word family below.
- **The replacement must be identifier-aware, not a substring pass.** `advisory` contains `visor`; a blind `s/visor/pluto/gi` turns it into `adplutoy`. The full set across all 923 commits, scanned 2026-09-10, is: `advisory`, `advisories`, `advisory_reserve`, `PARTIAL_READ_ADVISORY`, `a_complete_read_carries_no_advisory`, `a_tiny_budget_drops_the_advisory_rather_than_failing`, `supervisor`, `MutationSupervisor`, `StartupSupervisor`, and `a_settled_supervisor_hands_out_a_fresh_token`.

  `divisor` joins them (`pluto-engine/src/context.rs`), found during the Phase E sweep and missed by the 2026-09-10 scan because that scan searched for `advisor|supervisor|improvisor` by name instead of for the pattern. Scan for `visor` preceded by a letter, not for a list of words you thought of.

  The `supervisor` half of that list appears **only in history** — those types were deleted before the current tree. A pattern validated against a working-copy grep would therefore look correct and still corrupt `MutationSupervisor` into `MutationSuperpluto` in a hundred old commits, where nothing compiles it and no gate would ever notice. Anchor the pattern on `visor` not preceded by a letter, and re-run this scan immediately before the rewrite rather than trusting this list — it is a point-in-time result.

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

#### The exception audit after the rewrite

Scan every blob of every commit of every ref for `visor`, case-insensitively. Permitted survivors, and nothing else:

1. The preserve list above, in the commits that introduced it (Phase C onward).
2. The protected-word family — `advisory`, `advisories`, `advisory_reserve`, `divisor`, `supervisor` and friends — anywhere.
3. The two rename documents, `PLUTO_RENAME_HANDOFF.md` and `pluto-brand-ideas.md`, which describe the rename and must keep naming the old identifiers.

`github.com/dragfire/visor` is **not** on this list any more: the hosted repository was deleted on 2026-09-10 and those URLs were renamed to `/pluto` in Phase E. A surviving hit of that form is a miss, not an exception.

The rewrite does not address the unrotated provider keys recorded in the leaked-keys note. Those were exposed in readable git objects before the 2026-08-15 purge, and rotation remains the only fix.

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
| Theme delivery | Ember available in staged install outside repo; custom theme still wins; invalid theme retains existing typed-error/warned fallback semantics; studio/catalog role parity and contrast pass |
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
