# Agent Instructions — pluto-tui

Scoped rules for this crate. The repo-wide rules in ../AGENTS.md still apply,
and the full UI test gate lives in ../pluto-cli/AGENTS.md because the two
crates are gated together.

## Test gate
- Green before merge: `cargo test -p pluto-tui --all-features --all-targets`
- `--all-targets` is required because it runs `examples/todo.rs`, the
  application-independent acceptance test for the `pluto-tui` framework.
- `--all-features` is required because `markdown` is default-off; without it,
  its 19 tests do not compile.
- `cargo check -p pluto-tui --all-targets` must compile, and
  `cargo clippy -p pluto-tui --all-targets -- -D warnings` must be clean.

## Framework boundary
- Keep Pluto application types and render-policy fields out of the framework:
  `rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src`
  must produce no matches. This boundary check catches application coupling
  that can compile and pass rendering tests unnoticed.
- `theme::tests::studio_role_lists_cover_every_shipped_role` passes under
  `-p pluto-tui` and fails under `--workspace`. See "Feature unification" in
  ../AGENTS.md — the workspace build is what ships.
