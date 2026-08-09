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
