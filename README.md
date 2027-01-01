# Pluto

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![Rust 1.94+](https://img.shields.io/badge/rust-1.94%2B-orange.svg)](https://www.rust-lang.org)
[![Status: active development](https://img.shields.io/badge/status-active%20development-yellow.svg)](docs/ROADMAP.md)

A coding agent for your terminal, built in Rust.

**Pluto doesn’t bundle a model.** Use an OpenRouter, OpenCode Zen, or OpenCode
Go API key to access hosted models, including open-weight models. For local inference, any
server that supports OpenAI-compatible Chat Completions with streaming and tool
calling should work.

![Pluto's terminal interface coordinating subagents to build a tic-tac-toe game](docs/assets/pluto-tic-tac-toe.gif)

> **Pre-1.0:** Configuration, session data, and Rust APIs may change without
> notice. Pin a commit if you depend on Pluto.

## What it does

- Reads, searches, and edits files; runs shell commands with approval and
  sandbox controls.
- Delegates parallel work to subagents. Press `Alt+a` to inspect them.
- Opens the session picker with `/resume`. `pluto --resume` resumes the latest
  session in the current workspace; `pluto --sessions` lists saved sessions.
- Switches models with `/model`, agents with `/agent`, and themes with `/theme`.
  In the model picker, `Enter` saves a default and `Alt+S` switches for this
  session only.
- Supports OpenRouter, OpenCode Zen, OpenCode Go, local LM Studio, and custom OpenAI-compatible
  endpoints.

## Install

Install with Rust 1.94 or newer:

```bash
cargo install --locked --git https://github.com/dragfire/pluto --bin pluto pluto-cli
```

Development uses the stable toolchain selected in `rust-toolchain.toml`. Run
`rustup update stable` to update it.

## Quick start

Try the scripted UI demo without credentials or network access:

```bash
pluto --mock
```

Choose one provider:

| Provider | What you need | Setup |
|---|---|---|
| OpenRouter | API key | `pluto providers add openrouter` |
| OpenCode Zen | API key | `pluto providers add opencode` |
| OpenCode Go | Go API key | `pluto providers add opencode-go` |
| LM Studio (built-in) | Local server with a tool-capable model; no API key | `pluto providers add lmstudio` |
| Custom local server (e.g. an Unsloth model served by `llama.cpp`) | Server base URL. Setup prompts for an API key | [Configuration guide](docs/CONFIGURATION.md#providers-and-models) |

Then run `pluto` and choose a model. Provider keys are checked before
Pluto stores them in `~/.pluto/credentials.toml`, separate from configuration.
`/model` opens the picker again.

In the composer, `Up` and `Down` recall submitted prompts; moving past the newest
prompt restores your draft. With the `/` command menu open, those keys move the
menu selection instead.

## Trust and data

Use Pluto in a workspace you trust. Prompts and relevant source context are sent
to the selected model provider, and session history is stored under `~/.pluto/`.
Tools can read and change workspace files. Pluto asks before its file tools touch
[files outside the workspace](docs/TOOLS.md#files-outside-the-workspace), also
with `/yolo`. Bash uses an available sandbox when possible; sandboxed commands
can still access the network. When no sandbox is available, Pluto asks before
running a command on the host. `/yolo` toggles automatic approval of other
permission requests; enable it only when you trust the requested operations.

## Other interfaces

Run this from the repository root. `pluto run` prints the final answer to
stdout and writes structured events to the `--events` JSONL file
(`pluto.events/v6`). The prompt, state, and events paths are created outside
the task workspace. This example uses the model you configured above:

```bash
run_dir="$(mktemp -d)"
mkdir -p "$run_dir/state"
printf '%s\n' 'Summarize this repository in three bullets.' > "$run_dir/prompt.txt"

pluto run \
  --prompt-file "$run_dir/prompt.txt" \
  --workspace "$PWD" \
  --state-dir "$run_dir/state" \
  --events "$run_dir/events.jsonl"
```

`pluto acp` serves Agent Client Protocol over stdio and reserves stdout for
protocol messages. See the [ACP and Zed setup](docs/TOOLS.md#zed-setup).

## Documentation

- [Configuration and providers](docs/CONFIGURATION.md)
- [Built-in tools and approvals](docs/TOOLS.md)
- [Custom agents](docs/AGENTS_AUTHORING.md)
- [Headless event schema, v6](docs/pluto.events.v6.schema.json)
- [Architecture](docs/ARCHITECTURE.md) · [roadmap](docs/ROADMAP.md)

## Contributing

Run the quick local gate with `cargo xtask fast`. Before opening a PR, run
`cargo xtask full`; CI runs the full gate on Linux and macOS for pull requests
and pushes to `master`. The full gate needs `tmux` on `PATH`.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in this work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.
