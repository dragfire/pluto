# Pluto

Terminal-native AI coding agent built in Rust. The demo below shows tool batching, code edits, and a verified handoff at 3× speed.

![Pluto terminal demo](docs/assets/pluto-demo.gif)

## Features

- Streams responses from OpenAI-compatible and Google providers.
- Executes workspace tools with explicit permission controls.
- Persists sessions and supports resumable agent workflows.

## Run

```bash
cargo run -p pluto-cli -- --mock
```

For a configured provider, run `cargo run -p pluto-cli`.

To connect an ACP-compatible editor such as Zed, use:

```bash
cargo run -p pluto-cli -- acp
```

The ACP server keeps stdout protocol-only. Use `--agent`, `--agent-file`,
`--model`, `--context-limit`, or `--yolo` to select the same engine
configuration available to the interactive CLI.
