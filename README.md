# Pluto

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![Rust 1.94+](https://img.shields.io/badge/rust-1.94%2B-orange.svg)](https://www.rust-lang.org)
[![Status: active development](https://img.shields.io/badge/status-active%20development-yellow.svg)](#status)

A terminal-native AI coding agent, written in Rust.

> **Active development, pre-1.0.** It works and is used daily, but interfaces,
> configuration, and on-disk formats change without notice. Pin a commit if you
> depend on it.

![Pluto terminal demo](docs/assets/pluto-demo.gif)

*Tool batching, code edits, and a verified handoff, at 3× speed.*

## Install

Tagged [GitHub releases](https://github.com/dragfire/pluto/releases) publish
prebuilt archives for Linux x86_64 and macOS ARM64. Each archive includes the
binary, its checksum, and build metadata.

```bash
cargo install --git https://github.com/dragfire/pluto pluto-cli
```

Building from source needs Rust 1.94 or newer — the floor comes from the
dependency graph (`sqlx 0.9`), not from the edition. `cargo install` places a
single `pluto` binary on your path.

From a checkout:

```bash
cargo build --release -p pluto-cli   # binary at target/release/pluto
```

## Quickstart

See the interface immediately, with no credentials and no network:

```bash
pluto --mock
```

To use a real model, add a provider. Pluto prompts for the key with echo
disabled, verifies it before storing anything, and refreshes the machine-owned
model catalog:

```bash
pluto providers add openrouter
pluto
```

That is the whole setup. `~/.pluto/config.toml` is created on first launch;
discovered models are cached in `~/.pluto/models.toml`, while hand-written
`[models.*]` entries remain configuration overrides.
keys go in `~/.pluto/credentials.toml` and are **never** written to
`config.toml`. An environment variable — `OPENROUTER_API_KEY`,
`OPENCODE_API_KEY`, or a custom `api_key_env` — outranks the stored key, so a
shell export can override for a single run.

Inside the TUI, `/model` picks a model, `/agent` switches agents, `/provider
add` adds an endpoint without leaving the session, and `/theme` changes theme.
Up/Down recall the prompts you have submitted this session, bash-style: Up
walks to older entries, Down comes back, and past the newest one your unsent
draft is restored. While the `/` command menu is open, Up/Down steer its own
selection instead.

`openrouter`, `opencode`, and `lmstudio` (local, no key) are built in; any other
name is a custom OpenAI-compatible endpoint needing a `base_url` and
`api_key_env`. Full reference:
[`docs/CONFIGURATION.md`](docs/CONFIGURATION.md).

## Other ways to run it

```bash
pluto run                # headless; emits JSONL events
pluto acp                # ACP server over stdio, stdout kept protocol-only
pluto models list        # inspect the synced catalog
pluto providers list
```

`pluto acp` accepts `--agent`, `--agent-file`, `--model`, `--context-limit`,
`--yolo`, and `--verbose` to select the same engine configuration as the
interactive CLI. Zed setup instructions are in
[`docs/TOOLS.md`](docs/TOOLS.md).

## Repo layout

Each crate has its own README with more detail.

| Crate | Role |
|---|---|
| [`pluto-engine`](pluto-engine/README.md) | Core library: agent state machine, providers, tool registry and execution policy, SQLite store |
| [`pluto-cli`](pluto-cli/README.md) | The `pluto` binary: TUI, headless runner, ACP bootstrap |
| [`pluto-tui`](pluto-tui/README.md) | Application-independent terminal framework — frame compiler, repaint driver, themes. Knows nothing about Pluto; CI enforces the boundary |
| [`pluto-acp`](pluto-acp/README.md) | Agent Client Protocol server layer |
| [`repomap`](repomap/README.md) | tree-sitter repo mapping. **Not yet wired into the engine or CLI** |
| [`xtask`](xtask/README.md) | The repo's test gate, as a program |

`integrations/harbor/` is a separate Python harness for evaluating Pluto
against Harbor and Terminal-Bench, with its own README.

## Status

Under active development. Every crate is `0.1.0`; there is no stability
promise yet for the config schema, the session database, or any Rust API.
Expect breaking changes between commits, and read the commit log before
upgrading a checkout you rely on. The headless JSONL event stream is the one
exception: it carries an explicit schema version
([`docs/pluto.events.v2.schema.json`](docs/pluto.events.v2.schema.json)).

See [`docs/ROADMAP.md`](docs/ROADMAP.md) for what is planned and
[`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) for how it fits together.

## Contributing

[`AGENTS.md`](AGENTS.md) is the single source of engineering rules for this
repo — read it first. Run the checkout with `cargo run -p pluto-cli -- --mock`.

The gate is a program, so there is one definition of green:

```bash
cargo xtask fast    # fmt, clippy, and the tests that run in seconds
cargo xtask full    # what should pass before a change lands
cargo xtask deep    # adds the 1024-case repaint sweep
```

Pull requests and pushes to `master` run the fast gate in CI. Please run `full`
before opening a PR; the broader suites remain the contributor's pre-landing
gate. The tmux integration tests need `tmux` on `PATH`.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in this work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.
