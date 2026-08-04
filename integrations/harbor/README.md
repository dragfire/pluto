# Pluto Harbor integration

This package is pinned to Harbor commit
`97e65926410ba6b9cef15cd5d9bf9a0c700cef26` and emits ATIF-v1.7.

Install and validate:

```sh
uv sync --extra dev
uv run pytest
uv run ruff check .
uv run ruff format --check .
uv run mypy src tests mock_openai
```

Run the internal gate after publishing the Linux x86-64 artifact:

```sh
uv run python internal_gate/run_gate.py \
  --model PROVIDER/MODEL \
  --release-url HTTPS_IMMUTABLE_BINARY_URL \
  --release-sha256 SHA256
```

Build and run the deterministic Docker-reachable mock OpenAI gate:

```sh
uv run python mock_openai/build_local.py
uv run python mock_openai/run_gate.py \
  --local-binary artifacts/pluto
```

Run the same scenario through the production release installation path:

```sh
uv run python mock_openai/run_gate.py \
  --release-url HTTPS_IMMUTABLE_PLUTO_URL \
  --release-sha256 SHA256
```

Both modes run one trial in an isolated Compose project and write a
`gate-lock.json` containing the binary, source, Harbor, model, sidecar, and
scenario identities. Add `--keep-containers` only for debugging.

Copy `evaluation/manifest.example.json`, replace its release/model/prompt
placeholders, and run:

```sh
uv run python evaluation/run_funnel.py evaluation/manifest.json
```

The Terminal-Bench digest in the example manifest is a deterministic SHA-256
over every exported task file from
`terminal-bench/terminal-bench-2-1@latest` resolved on 2026-08-03. Each file
contributes its relative path length/path and content length/content in sorted
path order. Official runs must retain the resolved Harbor lock artifacts as the
authoritative registry digest.
