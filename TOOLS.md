# Pluto Tools Reference

All tools are defined in `pluto-engine/src/tools.rs` and registered via `build_registry()` using the `[tools]` section of `pluto.toml`. Each tool implements the `Tool` trait, which requires a `name()`, `description()`, JSON `schema()`, and an `execute()` method.

---

## `read_file`

**Description:** Reads the exact contents of a file from the local filesystem.

**Arguments:**

| Field | Type | Description |
|---|---|---|
| `absolute_path` | `string` | Absolute path to the file. Resolved and sandboxed through `ExecutionContext`. |

**Behavior:**
- The path is resolved relative to the workspace root via `ExecutionContext::resolve_sandboxed()`.
- If the resolved path falls outside the workspace root, the tool returns a permission-denied error.
- Returns the full file contents as a string.

---

## `write_file`

**Description:** Creates or overwrites a file with the exact provided content.

**Arguments:**

| Field | Type | Description |
|---|---|---|
| `absolute_path` | `string` | Absolute path to the file. Resolved and sandboxed through `ExecutionContext`. |
| `content` | `string` | The exact content to write. |

**Behavior:**
- The path is resolved relative to the workspace root via `ExecutionContext::resolve_sandboxed()`.
- If the resolved path falls outside the workspace root, the tool returns a permission-denied error.
- Parent directories are created automatically if they don't exist (`fs::create_dir_all`).
- Returns a success message with the written path.

---

## `bash`

**Description:** Executes a bash command in a sandboxed shell process and returns stdout/stderr.

**Arguments:**

| Field | Type | Description |
|---|---|---|
| `command` | `string` | The shell command to execute via `sh -c`. |

**Behavior:**
- Spawns a `tokio::process::Command` running `sh -c <command>`.
- Captures both stdout and stderr.
- Output is truncated to **4,096 characters**; if exceeded, appends `...[OUTPUT TRUNCATED]...`.
- On a non-zero exit code, returns an error containing the exit status and stderr content.
- Does **not** use `ExecutionContext` sandboxing (runs in the host shell environment).

---

## `list_dir`

**Description:** Lists the contents of a directory.

**Arguments:**

| Field | Type | Description |
|---|---|---|
| `absolute_path` | `string` | Absolute path to the directory. Resolved and sandboxed through `ExecutionContext`. |

**Behavior:**
- The path is resolved relative to the workspace root via `ExecutionContext::resolve_sandboxed()`.
- If the resolved path falls outside the workspace root, the tool returns a permission-denied error.
- Returns a sorted list of entries prefixed with `[DIR]`, `[FILE]`, or `[LNK]`.

---

## `ExecutionContext`

Not a tool itself, but a shared context passed to every tool's `execute()` method.

| Field | Type | Description |
|---|---|---|
| `workspace_root` | `PathBuf` | The root directory that all file paths must resolve within. |

**`resolve_sandboxed(raw: &str) -> Result<PathBuf>`:**
- If `raw` is absolute, uses it as-is; if relative, joins it with `workspace_root`.
- Uses semantic path canonicalization (`fs::canonicalize`) to definitively resolve symlinks, `.`, and `..` components.
- If a file doesn't exist yet, it gracefully attempts to canonicalize its parent directory instead.
- Includes a strict security guard that violently rejects unresolved `..` components to prevent directory traversal bypasses.
- Validates that the final resolved path starts with `workspace_root`.
- Returns `Err` with a permission-denied message if the path escapes the workspace.

---

## Tool Registry

Tools are enabled in `pluto.toml`:

```toml
[tools]
enabled = ["read_file", "write_file", "bash"]
```

`build_registry()` iterates all built-in tools and registers only those whose names appear in `config.enabled`. Unknown tool names in the config produce a warning via `tracing::warn!`.

Each registered tool is wrapped in an OpenAI-compatible JSON schema envelope:

```json
{
  "type": "function",
  "function": {
    "name": "<tool_name>",
    "description": "<tool_description>",
    "parameters": { ... }
  }
}
```
