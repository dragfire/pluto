# pluto-cli

The `pluto` binary. Install and usage instructions live in the
[workspace README](../README.md); this file describes the crate.

It provides three frontends over the same `pluto-engine` core:

| Entry point | Module | Behavior |
|---|---|---|
| `pluto` | `runtime/event_loop.rs` | Interactive TUI. Crossterm input drives `ui::UiState`, `AgentEvent`s flow back |
| `pluto run` | `runtime/headless.rs` | Non-interactive. Same engine, a JSONL event sink instead of a terminal |
| `pluto acp` | `runtime/acp.rs` | Bootstraps the stdio ACP server from `pluto-acp` |

`runtime/bootstrap.rs` parses arguments and loads `~/.pluto/config.toml`;
`runtime/session.rs` owns process tasks and shutdown policy;
`runtime/effects.rs` handles `UiEffect`s (runner calls, database, theme);
`runtime/renderer.rs` turns a frame into terminal bytes.

## The UI is a reducer

`ui/` is state-first: `UiState::reduce(UiEvent) -> UiEffect`. `Screen` is the
centralized state, `components/` holds region views and behaviors, and
`view/layout.rs` composes them. Nothing in `ui/` writes to a terminal — span
encoding, frame compilation, and repaint planning all belong to
[`pluto-tui`](../pluto-tui/README.md).

The payoff is that almost the entire interface is testable in-process against a
`VirtualTerminal`, with no pty involved.

## Tests

```bash
cargo test -p pluto-cli
```

Beyond ordinary unit tests and `insta` goldens (`src/ui/snapshots/`), two suites
are worth knowing about:

**The repaint sweep.** `ui::repaint_invariants` is a `proptest` sweep over
(step sequence × width × height × layout) asserting five properties: scrollback
is append-only, the emission watermark never rewinds, no row reaches the
wrap-pending final column, live lines stay on screen and in order, and only
cemented content reaches scrollback. Run it hard before touching layout, the
driver, or scrollback planning:

```bash
PROPTEST_CASES=1024 cargo test -p pluto-cli repaint_invariants
```

**Real-terminal tests.** `tests/tmux_interrupts.rs` and
`tests/tmux_resize_reflow.rs` drive an actual terminal, covering what unit
tests structurally cannot: key translation, modal input precedence, native
scrollback and reflow, process-group cleanup, and persistence across a restart.
They need `tmux` on `PATH`.

Every bug found by a golden, a manual repro, or the sweep also gets a named
test in `ui::regression_seeds`. The seed records *what* is guarded; the sweep
is *how* it was found.

## License

MIT OR Apache-2.0, at your option. See the [workspace README](../README.md).
