# Pluto Tools Reference

All built-in tools are registered by `pluto_engine::tools::build_registry`.
Built-in agents have code-defined access: `build` receives every tool, while
`plan` receives the read-only inspection tools. Custom agents select tools with
their `tools = "all" | "none" | [...]` setting.

## `read_file`

Reads regular UTF-8 files inside the workspace. `absolute_path` is required.
Optional `start_line` and `end_line` are positive, one-based and inclusive;
`include_line_numbers`, `include_metadata`, and `force` default to `false`.

An untruncated default read preserves the exact file contents. Ranged or
truncated reads contain complete lines only and end with JSON metadata that
reports the SHA-256 digest, total and returned line ranges, truncation, and the
next line. Use `start_line`/`end_line` when a file exceeds the configured output
budget, or to look at one region of a large file.

A whole-file read is recorded in a per-session ledger keyed by canonical path.
Reading the same path again while its digest is unchanged returns a short notice
naming the digest and line count rather than the content, on the grounds that
the earlier read is still in the conversation; `force: true` returns the content
anyway. Ranged and truncated reads are outside the ledger entirely — they
neither answer from it nor record into it, because a window says nothing about
the rest of the file.

## `list_directory`

Lists directory entries inside the workspace. `absolute_path` is optional and
defaults to the workspace root; `max_depth` defaults to `1` and is capped at
`8`; `include_ignored` defaults to `false`.

The walk is sorted and, by default, skips dot-prefixed and git-ignored entries.
Directories are printed with a trailing `/`, files with a tab and their size in
bytes (`-` when unreadable). Output ends with a JSON summary reporting entry,
directory, and file counts plus whether the listing was truncated by the output
budget. Prefer one call with a larger `max_depth` over one call per level, and
prefer this over `bash("ls")` — shell listings never collapse in the transcript.

## `write_file`

Atomically mutates a regular UTF-8 file inside the workspace.

| Field | Type | Default |
|---|---|---|
| `absolute_path` | string | required |
| `content` | string | required |
| `mode` | `overwrite`, `create`, or `append` | `overwrite` |
| `create_parent_dirs` | boolean | `true` |
| `expected_sha256` | 64-digit hexadecimal string | omitted |

`create` fails if the target exists and cannot be combined with
`expected_sha256`. `append` requires an existing file. A supplied digest must
match before mutation. Writes use a synced same-directory temporary file,
preserve existing permissions, and enforce `[runtime].max_file_bytes`.

## `edit_file`

Atomically replaces exactly one occurrence of non-empty `old_text` with
`new_text`. It accepts `absolute_path` and optional `expected_sha256`.
Zero matches, multiple matches, identical old/new text, digest conflicts,
non-UTF-8 input, special files, and oversized results fail without mutation.

## `bash`

Runs a command through Pluto's native workspace runner by default. On macOS,
the current backend uses Seatbelt via the system `sandbox-exec`: persistent
writes are limited to the workspace, host files remain readable so installed
toolchains work, the OS temporary directory is writable scratch space, and
network access is denied. These are explicit capabilities—not a claim that the
command cannot observe anything outside the workspace.

On a platform without a supported native backend, the same call enters the
host-approval flow instead of running unrestricted. `execution = "host"`
requests that flow explicitly. The interactive agent pauses until the user
allows the exact tool-call batch once or denies it. Headless mode has no trusted
approval channel and therefore denies every host request.

An external runner is an optional override for stronger isolation or another
container/runtime backend. It is an argv-configured executable, not a shell
template. Pluto starts it in the workspace, removes configured provider
credentials from its process environment, and writes one JSON object to stdin:

```json
{"protocol":"pluto.external-runner/v1","workspace":"/absolute/workspace","command":"cargo test"}
```

The runner must execute the command inside its container or sandbox. Its
stdout, stderr, and exit status become the tool result. Pluto independently
enforces its output and wall-clock limits and kills the runner on timeout. The
runner remains responsible for terminating descendants inside its boundary. A
runner may wrap Docker, Podman, a VM, or a platform-native sandbox;
the protocol deliberately does not make the engine depend on one backend.

Without `[tools.sandbox_runner]`, the native backend is used; this configuration
does not introduce a Docker, Podman, image-download, or daemon dependency.

## Runtime limits

`ExecutionPolicy` controls command timeout, tool output size, excluded
environment variables, and the maximum final file size. The file-size limit
defaults to 16 MiB and can be configured with `[runtime].max_file_bytes`,
`pluto run --max-file-bytes`, or the Harbor agent's `max_file_bytes` kwarg.

Existing paths are canonicalized before access. Write targets canonicalize the
nearest existing ancestor. Both are rejected if they escape the workspace, and
mutation targets are revalidated immediately before persistence.

```toml
[tools]
max_output_bytes = 65536
command_timeout_secs = 120

[tools.sandbox_runner]
executable = "/path/to/pluto-sandbox-runner"
args = ["--profile", "coding-agent"]

[runtime]
max_file_bytes = 16777216
```
