#!/usr/bin/env python3
"""Compare pinned WezTerm and tmux pane state after production encoder bytes."""

from __future__ import annotations

import datetime as dt
import hashlib
import json
import os
import pathlib
import platform
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import uuid

from run_fidelity import (
    ProbeError,
    capture_parts,
    collect_quiet_captures,
    command_record,
    cursor_observation,
    open_producer_fifo,
    write_fifo,
    write_json,
)


HERE = pathlib.Path(__file__).resolve().parent
ARTIFACTS = HERE / "artifacts"
CONFIG_TEMPLATE = HERE / "comparison_config.lua"
ENCODER_MANIFEST = HERE / "encoder" / "Cargo.toml"
RUNTIME_BASE = pathlib.Path("/private/tmp/wezterm-headless-run")
SCROLLBACK_LIMIT = 200
TMUX_HISTORY_LIMIT = 10_000


def parse_encoder_output(raw: bytes) -> list[dict[str, object]]:
    cases: list[dict[str, object]] = []
    for line in raw.decode("ascii").splitlines():
        fields = line.split("\t")
        if len(fields) != 4:
            raise ProbeError(f"encoder emitted malformed case record: {line!r}")
        name, width, height, encoded_hex = fields
        if not encoded_hex or len(encoded_hex) % 2:
            raise ProbeError(f"encoder emitted malformed byte hex for {name}")
        cases.append({
            "name": name,
            "width": int(width),
            "height": int(height),
            "bytes": bytes.fromhex(encoded_hex),
        })
    expected_names = [
        "scroll-top0-bottom5", "scroll-top1-bottom4",
        "clear-visible-empty", "clear-visible-partial", "clear-visible-full",
        "clear-visible-blank-middle", "clear-visible-explicit-blank-tail",
        "clear-from-cursor-down-empty", "clear-from-cursor-down-partial", "clear-from-cursor-down-full",
        "clear-from-cursor-down-blank-middle", "clear-from-cursor-down-explicit-blank-tail",
    ]
    if [case["name"] for case in cases] != expected_names:
        raise ProbeError(f"encoder case set/order differs from the bounded plan: {[case['name'] for case in cases]}")
    return cases


def cell_count(row: str, cell_widths: dict[str, int] | None = None) -> int:
    total = 0
    for char in row:
        if char.isascii():
            total += 1
        elif cell_widths is not None and char in cell_widths:
            total += cell_widths[char]
        else:
            raise ProbeError(f"row contains a Unicode scalar without a verified cell width: U+{ord(char):04X}")
    return total


def padded_rows(
    rows: list[str], width: int, label: str, cell_widths: dict[str, int] | None = None,
) -> list[str]:
    padded: list[str] = []
    for index, row in enumerate(rows):
        cells = cell_count(row, cell_widths)
        if cells > width:
            raise ProbeError(f"{label} row {index} has {cells} cells in a {width}-cell pane")
        padded.append(row + (" " * (width - cells)))
    return padded


def tmux_rows(
    raw: bytes, expected: int, width: int, label: str,
    cell_widths: dict[str, int] | None = None,
) -> list[str]:
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as error:
        raise ProbeError(f"{label} is invalid UTF-8 at byte {error.start}") from error
    lines = text.split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    rows = [line[:-1] if line.endswith("\r") else line for line in lines]
    if len(rows) != expected:
        raise ProbeError(f"{label} returned {len(rows)} rows, expected {expected}")
    return padded_rows(rows, width, label, cell_widths)


def first_difference(left: list[str], right: list[str]) -> dict[str, object] | None:
    for index in range(max(len(left), len(right))):
        left_row = left[index] if index < len(left) else None
        right_row = right[index] if index < len(right) else None
        if left_row != right_row:
            cell = None
            if left_row is not None and right_row is not None:
                cell = next((
                    offset for offset, (wezterm_cell, tmux_cell) in enumerate(zip(left_row, right_row))
                    if wezterm_cell != tmux_cell
                ), min(len(left_row), len(right_row)))
            return {"row": index, "cell": cell, "wezterm": left_row, "tmux": right_row}
    return None


def compare_observations(wezterm: dict[str, object], tmux: dict[str, object]) -> dict[str, object]:
    differences: list[dict[str, object]] = []
    if wezterm["geometry"] != tmux["geometry"]:
        differences.append({"field": "geometry", "wezterm": wezterm["geometry"], "tmux": tmux["geometry"]})
    for section in ("history_rows", "screen_rows"):
        difference = first_difference(wezterm[section], tmux[section])
        if difference is not None:
            differences.append({"field": section, **difference})
    if wezterm["history_row_count"] != tmux["history_row_count"]:
        differences.append({
            "field": "history_row_count",
            "wezterm": wezterm["history_row_count"],
            "tmux": tmux["history_row_count"],
        })
    if wezterm["neutral_cursor"] != tmux["neutral_cursor"]:
        differences.append({
            "field": "cursor",
            "wezterm": wezterm["neutral_cursor"],
            "tmux": tmux["neutral_cursor"],
        })
    return {
        "equal": not differences,
        "differences": differences,
        "first_difference": differences[0] if differences else None,
    }


class ProbeRun:
    def __init__(self, artifact_dir: pathlib.Path, wezterm_bin: pathlib.Path, server_bin: pathlib.Path, tmux_bin: pathlib.Path):
        self.artifact_dir = artifact_dir
        self.wezterm_bin = wezterm_bin
        self.server_bin = server_bin
        self.tmux_bin = tmux_bin
        self.commands: list[dict[str, object]] = []

    def command(
        self,
        executable: str,
        args: list[str],
        label: str,
        *,
        cwd: pathlib.Path,
        env: dict[str, str],
        timeout: float = 10,
    ) -> subprocess.CompletedProcess[bytes]:
        command = [executable, *args]
        result = subprocess.run(command, cwd=cwd, env=env, capture_output=True, timeout=timeout)
        record = command_record(command, result)
        record["label"] = label
        record["observed_at_utc"] = dt.datetime.now(dt.timezone.utc).isoformat()
        self.commands.append(record)
        write_json(self.artifact_dir / "commands.json", self.commands)
        return result

    def require(
        self,
        executable: str,
        args: list[str],
        label: str,
        *,
        cwd: pathlib.Path,
        env: dict[str, str],
        timeout: float = 10,
    ) -> subprocess.CompletedProcess[bytes]:
        result = self.command(executable, args, label, cwd=cwd, env=env, timeout=timeout)
        if result.returncode != 0:
            raise ProbeError(f"{label} returned {result.returncode}: {result.stderr.decode(errors='replace')}")
        return result


def build_encoder(artifact_dir: pathlib.Path, build_root: pathlib.Path) -> pathlib.Path:
    cargo = shutil.which("cargo")
    if cargo is None:
        raise ProbeError("cargo is unavailable")
    project_root = pathlib.Path(__file__).resolve().parents[3]
    build_root.mkdir(mode=0o700, parents=True, exist_ok=True)
    source_copy = artifact_dir / "encoder-source"
    (source_copy / "src").mkdir(mode=0o700, parents=True)
    shutil.copy2(ENCODER_MANIFEST, source_copy / "Cargo.toml")
    shutil.copy2(ENCODER_MANIFEST.parent / "Cargo.lock", source_copy / "Cargo.lock")
    shutil.copy2(ENCODER_MANIFEST.parent / "src" / "main.rs", source_copy / "src" / "main.rs")
    tool_env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin:/usr/sbin:/sbin"),
        "HOME": str(pathlib.Path.home()),
        "CARGO_HOME": str(pathlib.Path.home() / ".cargo"),
        "RUSTUP_HOME": str(pathlib.Path.home() / ".rustup"),
        "LC_ALL": "C.UTF-8",
        "LANG": "C.UTF-8",
    }
    command = [
        cargo,
        "build",
        "--offline",
        "--manifest-path",
        str(ENCODER_MANIFEST),
        "--bin",
        "wezterm-encoder-cases",
        "--target-dir",
        str(build_root),
    ]
    result = subprocess.run(command, cwd=project_root, env=tool_env, capture_output=True, timeout=180)
    write_json(artifact_dir / "encoder-build.json", {
        **command_record(command, result),
        "cwd": str(project_root),
        "offline": True,
        "path_dependency": str(project_root / "pluto-tui"),
        "manifest": str(ENCODER_MANIFEST),
        "source_sha256": {
            "Cargo.toml": hashlib.sha256(ENCODER_MANIFEST.read_bytes()).hexdigest(),
            "Cargo.lock": hashlib.sha256((ENCODER_MANIFEST.parent / "Cargo.lock").read_bytes()).hexdigest(),
            "src/main.rs": hashlib.sha256((ENCODER_MANIFEST.parent / "src" / "main.rs").read_bytes()).hexdigest(),
        },
    })
    if result.returncode != 0:
        raise ProbeError(f"offline production encoder build failed: {result.stderr.decode(errors='replace')}")
    return build_root / "debug" / "wezterm-encoder-cases"


def base_env(runtime_root: pathlib.Path) -> dict[str, str]:
    env = {
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin",
        "HOME": str(runtime_root / "home"),
        "XDG_CONFIG_HOME": str(runtime_root / "home" / ".config"),
        "XDG_RUNTIME_DIR": str(runtime_root / "run"),
        "XDG_CACHE_HOME": str(runtime_root / "cache"),
        "XDG_DATA_HOME": str(runtime_root / "data"),
        "TMPDIR": str(runtime_root),
        "LC_ALL": "C.UTF-8",
        "LANG": "C.UTF-8",
        "TERM": "xterm-256color",
        "TMUX_TMPDIR": str(runtime_root),
    }
    for name in ("home", "home/.config", "run", "cache", "data", "snapshots"):
        (runtime_root / name).mkdir(mode=0o700, parents=True, exist_ok=True)
    return env


def wezterm_cli(wezterm_bin: pathlib.Path, config_path: pathlib.Path, *args: str) -> list[str]:
    return [
        str(wezterm_bin), "--config-file", str(config_path), "cli", "--prefer-mux",
        "--no-auto-start", *args,
    ]


def parse_tmux_state(
    probe: ProbeRun,
    tmux_bin: pathlib.Path,
    socket_path: pathlib.Path,
    pane_id: str,
    width: int,
    height: int,
    marker: str,
    case_dir: pathlib.Path,
    runtime_root: pathlib.Path,
    env: dict[str, str],
    capture_number: int,
    cell_widths: dict[str, int] | None = None,
) -> dict[str, object]:
    tmux_prefix = ["-S", str(socket_path), "-f", "/dev/null"]
    metadata_format = "#{history_size}|#{history_limit}|#{pane_width}|#{pane_height}|#{cursor_x}|#{cursor_y}|#{cursor_flag}|#{pane_title}"
    metadata_command = tmux_prefix + ["display-message", "-p", "-t", pane_id, metadata_format]
    metadata_result = probe.require(
        str(tmux_bin), metadata_command, f"tmux:metadata-{capture_number:03d}", cwd=runtime_root, env=env,
    )
    (case_dir / f"tmux-metadata-{capture_number:03d}.raw").write_bytes(metadata_result.stdout)
    fields = metadata_result.stdout.decode("utf-8").rstrip("\r\n").split("|", 7)
    if len(fields) != 8:
        raise ProbeError(f"tmux metadata has {len(fields)} fields: {fields!r}")
    history_count, history_limit, observed_width, observed_height, cursor_x, cursor_y = map(int, fields[:6])
    match fields[6]:
        case "0":
            visible = False
        case "1":
            visible = True
        case _:
            raise ProbeError(f"tmux reports unsupported cursor flag {fields[6]!r}")
    geometry = {"columns": observed_width, "rows": observed_height}
    if geometry != {"columns": width, "rows": height}:
        raise ProbeError(f"tmux pane geometry changed: {geometry}")
    if fields[7] != marker:
        raise ProbeError(f"tmux pane title changed after the completion marker: {fields[7]!r}")
    if history_limit != TMUX_HISTORY_LIMIT:
        raise ProbeError(f"tmux history limit is {history_limit}, expected {TMUX_HISTORY_LIMIT}")

    def capture(start: str, end: str, label: str, expected_rows: int) -> list[str]:
        command = tmux_prefix + [
            "capture-pane", "-p", "-N", "-t", pane_id, "-S", start, "-E", end,
        ]
        result = probe.require(str(tmux_bin), command, f"tmux:{label}", cwd=runtime_root, env=env)
        (case_dir / f"tmux-{label}.raw").write_bytes(result.stdout)
        return tmux_rows(result.stdout, expected_rows, width, f"tmux {label}", cell_widths)

    history = capture(f"-{history_count}", "-1", f"history-{capture_number:03d}", history_count) if history_count else []
    screen = capture("0", str(height - 1), f"screen-{capture_number:03d}", height)
    return {
        "geometry": geometry,
        "history_rows": history,
        "screen_rows": screen,
        "history_row_count": history_count,
        "screen_row_count": len(screen),
        "history_limit": history_limit,
        "history_at_limit": history_count >= history_limit,
        "history_truncated": False if history_count < history_limit else None,
        "neutral_cursor": {"x": cursor_x, "y": cursor_y, "visible": visible},
        "cursor_vendor": {"cursor_flag": fields[6]},
        "pane_title": fields[7],
        "metadata_command": metadata_command,
        "capture_number": capture_number,
    }


def start_tmux_case(
    probe: ProbeRun,
    tmux_bin: pathlib.Path,
    runtime_root: pathlib.Path,
    case_dir: pathlib.Path,
    case_name: str,
    width: int,
    height: int,
    bytes_to_send: bytes,
    marker: str,
    env: dict[str, str],
) -> dict[str, object]:
    socket_path = runtime_root / "tmux.sock"
    prefix = ["-S", str(socket_path), "-f", "/dev/null"]
    session = "pluto_probe_" + case_name.replace("-", "_")

    def invoke(args: list[str], label: str, timeout: float = 10) -> subprocess.CompletedProcess[bytes]:
        return probe.require(str(tmux_bin), prefix + args, label, cwd=runtime_root, env=env, timeout=timeout)

    invoke(["new-session", "-d", "-x", str(width), "-y", str(height), "-s", session, "/bin/sleep", "600"], "tmux:new-session")
    initial_pane = invoke(["list-panes", "-a", "-F", "#{pane_id}"], "tmux:list-initial-panes").stdout.decode().strip().splitlines()[0]
    invoke(["set-option", "-g", "history-limit", str(TMUX_HISTORY_LIMIT)], "tmux:set-history-limit")
    invoke(["set-option", "-g", "default-terminal", "screen"], "tmux:set-default-terminal")
    invoke(["set-option", "-g", "status", "off"], "tmux:disable-status")
    session_id = invoke(["display-message", "-p", "-t", initial_pane, "#{session_id}"], "tmux:session-id").stdout.decode().strip()
    pane_id = invoke(["new-window", "-d", "-P", "-F", "#{pane_id}", "-t", session_id, "/bin/sleep", "600"], "tmux:new-window").stdout.decode().strip()
    if not pane_id:
        raise ProbeError("tmux returned an empty pane id")
    invoke(["kill-window", "-t", initial_pane], "tmux:remove-initial-window")
    actual = invoke(["display-message", "-p", "-t", pane_id, "#{pane_width} #{pane_height}"], "tmux:initial-geometry").stdout.decode().strip()
    if actual != f"{width} {height}":
        raise ProbeError(f"tmux started pane at {actual!r}, expected {width} {height}")

    if not probe.commands or not any(item.get("label") == "tmux:help:capture-pane" for item in probe.commands):
        help_result = invoke(["list-commands", "capture-pane"], "tmux:help:capture-pane")
        invoke(["list-commands", "display-message"], "tmux:help:display-message")
        (case_dir / "tmux-command-help.txt").write_bytes(help_result.stdout)

    payload_path = case_dir / "tmux-delivery.bin"
    payload_path.write_bytes(bytes_to_send)
    shell_command = f"cat {shlex.quote(str(payload_path))}; exec /bin/sleep 600"
    invoke(["respawn-pane", "-k", "-t", pane_id, "/bin/sh", "-c", shell_command], "tmux:feed-bytes")
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        metadata_command = prefix + [
            "display-message", "-p", "-t", pane_id, "#{pane_title}|#{pane_width}|#{pane_height}",
        ]
        metadata_result = probe.require(
            str(tmux_bin), metadata_command, "tmux:wait-marker", cwd=runtime_root, env=env,
        )
        fields = metadata_result.stdout.decode("utf-8").rstrip("\r\n").split("|", 2)
        if len(fields) != 3:
            raise ProbeError(f"tmux readiness metadata is malformed: {fields!r}")
        if (int(fields[1]), int(fields[2])) != (width, height):
            raise ProbeError(f"tmux readiness geometry changed: {fields[1:3]}")
        if fields[0] == marker:
            break
        time.sleep(0.05)
    else:
        raise TimeoutError(f"tmux did not parse marker {marker!r}")

    quiet_states: list[dict[str, object]] = []
    quiet_events: list[dict[str, object]] = []
    for capture_number in range(1, 4):
        state = parse_tmux_state(
            probe, tmux_bin, socket_path, pane_id, width, height, marker,
            case_dir, runtime_root, env, capture_number,
        )
        signature = {key: value for key, value in state.items() if key != "capture_number"}
        if quiet_states:
            previous = {key: value for key, value in quiet_states[-1].items() if key != "capture_number"}
            if signature != previous:
                raise ProbeError(f"tmux quiet captures disagreed for {case_name}")
        quiet_states.append(state)
        quiet_events.append({"capture_number": capture_number, "captured_at_utc": dt.datetime.now(dt.timezone.utc).isoformat()})
        time.sleep(0.05)
    state = quiet_states[-1]
    state["captures_agree"] = True
    state["capture_events"] = quiet_events
    write_json(case_dir / "tmux-capture-events.json", quiet_events)
    return {"socket_path": str(socket_path), "pane_id": pane_id, "state": state}


def run_wezterm_case(
    probe: ProbeRun,
    wezterm_bin: pathlib.Path,
    server_bin: pathlib.Path,
    runtime_root: pathlib.Path,
    case_dir: pathlib.Path,
    case_name: str,
    width: int,
    height: int,
    bytes_to_send: bytes,
    marker: str,
    timeout: float,
) -> dict[str, object]:
    env = base_env(runtime_root)
    fifo_path = runtime_root / "input.fifo"
    os.mkfifo(fifo_path, 0o600)
    config_path = runtime_root / "config" / "config.lua"
    config_path.parent.mkdir(mode=0o700, exist_ok=True)
    config_path.write_text(CONFIG_TEMPLATE.read_text(encoding="utf-8"), encoding="utf-8")
    (case_dir / "wezterm-config.lua").write_text(config_path.read_text(encoding="utf-8"), encoding="utf-8")
    workspace = f"pluto-wezterm-compare-{case_name}-{uuid.uuid4().hex[:8]}"
    env.update({
        "WEZTERM_CONFIG_FILE": str(config_path),
        "WEZTERM_CONFIG_DIR": str(runtime_root / "config"),
        "WEZTERM_UNIX_SOCKET": str(runtime_root / "wezterm.sock"),
        "PLUTO_WEZTERM_ROOT": str(runtime_root),
        "PLUTO_WEZTERM_FIFO": str(fifo_path),
        "PLUTO_WEZTERM_WORKSPACE": workspace,
        "PLUTO_WEZTERM_COLUMNS": str(width),
        "PLUTO_WEZTERM_ROWS": str(height),
    })
    launch = [str(server_bin), "--config-file", str(config_path)]
    (case_dir / "wezterm-launch.json").write_text(json.dumps({"command": launch, "env": env}, indent=2) + "\n")
    stdout_path = case_dir / "wezterm-server.stdout"
    stderr_path = case_dir / "wezterm-server.stderr"
    stdout = stdout_path.open("wb")
    stderr = stderr_path.open("wb")
    server: subprocess.Popen[bytes] | None = None
    producer_fd: int | None = None
    cleanup: list[dict[str, object]] = []
    pane_id: str | None = None
    try:
        server = subprocess.Popen(launch, cwd=runtime_root, env=env, stdin=subprocess.DEVNULL,
                                  stdout=stdout, stderr=stderr, start_new_session=True)
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if server.poll() is not None:
                raise ProbeError(f"WezTerm server exited with status {server.returncode}")
            marker_path = runtime_root / "pane-id.txt"
            if (runtime_root / "mux-startup.marker").exists() and marker_path.exists():
                pane_id = marker_path.read_text(encoding="ascii").strip()
                break
            time.sleep(0.05)
        if pane_id is None:
            raise TimeoutError("WezTerm mux-startup did not create its pane")
        producer_fd = open_producer_fifo(fifo_path, deadline)
        list_command = wezterm_cli(wezterm_bin, config_path, "list", "--format", "json")
        pre_list = probe.require(str(wezterm_bin), list_command[1:], f"wezterm:{case_name}:list-before", cwd=runtime_root, env=env)
        (case_dir / "wezterm-list-before.json").write_bytes(pre_list.stdout)
        listed = json.loads(pre_list.stdout.decode("utf-8"))
        matching = [item for item in listed if str(item.get("pane_id")) == pane_id]
        if len(matching) != 1:
            raise ProbeError(f"WezTerm CLI list found {len(matching)} panes for {pane_id}")
        size = matching[0].get("size", {})
        if (size.get("cols"), size.get("rows")) != (width, height):
            raise ProbeError(f"WezTerm CLI initial geometry differs from {width}x{height}: {size}")

        write_fifo(producer_fd, bytes_to_send, time.monotonic() + timeout)
        snapshot_path = runtime_root / "snapshots" / "snapshot.json"
        captures, _identity = collect_quiet_captures(
            snapshot_path, case_dir, "wezterm", marker, None, timeout,
            list_command, runtime_root, env, pane_id, expected_geometry=(width, height),
        )
        snapshot = captures[-1]
        dimensions, history, screen = capture_parts(snapshot, case_name, expected_geometry=(width, height))
        cursor, vendor_cursor = cursor_observation(snapshot, dimensions)
        padded_history = padded_rows(history, width, "WezTerm history")
        padded_screen = padded_rows(screen, width, "WezTerm screen")
        observation = {
            "geometry": {"columns": width, "rows": height},
            "dimensions": dimensions,
            "history_rows": padded_history,
            "screen_rows": padded_screen,
        "history_row_count": len(padded_history),
        "screen_row_count": len(padded_screen),
            "scrollback_capacity": SCROLLBACK_LIMIT,
            "history_at_limit": len(padded_history) >= SCROLLBACK_LIMIT,
            "history_truncated": False if len(padded_history) < SCROLLBACK_LIMIT else None,
            "neutral_cursor": cursor,
            "cursor_vendor": vendor_cursor,
            "pane_title": snapshot["pane_title"],
            "raw_capture_file": "snapshot-wezterm-003.escapes",
            "raw_capture_sha256": hashlib.sha256(str(snapshot["raw_escapes"]).encode("ascii")).hexdigest(),
            "capture_events": json.loads((case_dir / "capture-events-wezterm.json").read_text(encoding="utf-8")),
        }
        if observation["pane_title"] != marker:
            raise ProbeError(f"WezTerm capture title differs from marker: {observation['pane_title']!r}")

        post_list = probe.require(str(wezterm_bin), list_command[1:], f"wezterm:{case_name}:list-after", cwd=runtime_root, env=env)
        (case_dir / "wezterm-list-after.json").write_bytes(post_list.stdout)
        post_panes = json.loads(post_list.stdout.decode("utf-8"))
        pane = next((item for item in post_panes if str(item.get("pane_id")) == pane_id), None)
        if pane is None:
            raise ProbeError("WezTerm CLI list omitted the observed pane")
        cli_visibility = {"Visible": True, "Hidden": False}.get(pane.get("cursor_visibility"))
        cli_cursor = {
            "x": pane.get("cursor_x"),
            "y": pane.get("cursor_y"),
            "visible": cli_visibility,
        }
        observation["cli_cursor"] = cli_cursor
        observation["cli_cursor_agrees_with_lua"] = (
            cli_cursor == cursor if None not in cli_cursor.values() else None
        )
        if observation["cli_cursor_agrees_with_lua"] is False:
            raise ProbeError(f"WezTerm CLI/Lua cursor mismatch: {cli_cursor} != {cursor}")
        write_json(case_dir / "observation-wezterm.json", observation)
        return observation
    except Exception:
        if (runtime_root / "snapshots" / "snapshot.json").exists():
            try:
                shutil.copy2(runtime_root / "snapshots" / "snapshot.json", case_dir / "last_snapshot.json")
            except OSError as caught:
                cleanup.append({"operation": "preserve-last-snapshot", "error": str(caught)})
        raise
    finally:
        if pane_id is not None:
            kill_command = wezterm_cli(wezterm_bin, config_path, "kill-pane", "--pane-id", str(pane_id))
            try:
                killed = subprocess.run(kill_command, cwd=runtime_root, env=env, capture_output=True, timeout=8)
                cleanup.append({"operation": "kill-pane", **command_record(kill_command, killed)})
            except Exception as caught:
                cleanup.append({"operation": "kill-pane", "error": str(caught)})
        if producer_fd is not None:
            try:
                os.close(producer_fd)
            except OSError as caught:
                cleanup.append({"operation": "close-producer-fifo", "error": str(caught)})
        if server is not None and server.poll() is None:
            server.terminate()
            try:
                server.wait(timeout=5)
                cleanup.append({"operation": "terminate-server", "returncode": server.returncode})
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait(timeout=5)
                cleanup.append({"operation": "kill-server", "returncode": server.returncode})
        stdout.close()
        stderr.close()
        try:
            shutil.rmtree(runtime_root)
            cleanup.append({"operation": "remove-runtime-root", "ok": True})
        except FileNotFoundError:
            cleanup.append({"operation": "remove-runtime-root", "ok": True, "already_missing": True})
        except OSError as caught:
            cleanup.append({"operation": "remove-runtime-root", "error": str(caught)})
        cleanup_error = any(
            "error" in item or (item.get("operation") == "kill-pane" and item.get("returncode") != 0)
            for item in cleanup
        )
        write_json(case_dir / "wezterm-cleanup.json", {
            "status": "cleanup_error" if cleanup_error else "complete",
            "steps": cleanup,
        })


def compare_case(
    case: dict[str, object],
    run: ProbeRun,
    tmux_bin: pathlib.Path,
    wezterm_bin: pathlib.Path,
    server_bin: pathlib.Path,
    artifact_root: pathlib.Path,
    timeout: float,
) -> dict[str, object]:
    name = str(case["name"])
    width = int(case["width"])
    height = int(case["height"])
    encoder_bytes = case["bytes"]
    if not isinstance(encoder_bytes, bytes):
        raise ProbeError(f"encoder bytes for {name} are not bytes")
    case_dir = artifact_root / name
    case_dir.mkdir(mode=0o700)
    marker = f"PLUTO-COMPARE-{name.upper()}-{uuid.uuid4().hex[:8]}"
    marker_bytes = f"\x1b]2;{marker}\x07".encode("ascii")
    delivered_bytes = encoder_bytes + marker_bytes
    (case_dir / "production-encoder.bin").write_bytes(encoder_bytes)
    (case_dir / "production-encoder.hex").write_text(encoder_bytes.hex() + "\n", encoding="ascii")
    (case_dir / "sync-marker.bin").write_bytes(marker_bytes)
    (case_dir / "delivered-bytes.bin").write_bytes(delivered_bytes)
    write_json(case_dir / "case.json", {
        "name": name,
        "geometry": {"columns": width, "rows": height},
        "sync_marker": marker,
        "production_encoder_bytes": len(encoder_bytes),
        "production_encoder_sha256": hashlib.sha256(encoder_bytes).hexdigest(),
        "production_encoder_hex": encoder_bytes.hex(),
        "sync_marker_hex": marker_bytes.hex(),
        "delivered_bytes_sha256": hashlib.sha256(delivered_bytes).hexdigest(),
        "delivered_bytes_file": "delivered-bytes.bin",
    })

    runtime_root = pathlib.Path(tempfile.mkdtemp(prefix="cmp-", dir=RUNTIME_BASE))
    os.chmod(runtime_root, 0o700)
    env = base_env(runtime_root)
    write_json(case_dir / "tmux-environment.json", env)
    tmux_state: dict[str, object] | None = None
    tmux_socket = runtime_root / "tmux.sock"
    wez_runtime = pathlib.Path(tempfile.mkdtemp(prefix="w-", dir=runtime_root))
    os.chmod(wez_runtime, 0o700)
    cleanup: list[dict[str, object]] = []
    error: str | None = None
    try:
        tmux_setup = start_tmux_case(
            run, tmux_bin, runtime_root, case_dir, name, width, height, delivered_bytes, marker, env,
        )
        tmux_socket = pathlib.Path(str(tmux_setup["socket_path"]))
        tmux_pane_id = str(tmux_setup["pane_id"])
        tmux_state = tmux_setup["state"]
        if not isinstance(tmux_state, dict):
            raise ProbeError("tmux state builder returned an invalid observation")
        write_json(case_dir / "observation-tmux.json", tmux_state)

        # The WezTerm root is per case; its socket, XDG state, and FIFO are not shared.
        observation_wez = run_wezterm_case(
            run, wezterm_bin, server_bin, wez_runtime, case_dir, name, width, height,
            delivered_bytes, marker, timeout,
        )
        if not isinstance(observation_wez, dict):
            raise ProbeError("WezTerm state builder returned an invalid observation")
        comparison = compare_observations(observation_wez, tmux_state)
        write_json(case_dir / "comparison.json", comparison)
        return {
            "name": name,
            "geometry": {"columns": width, "rows": height},
            "equal": comparison["equal"],
            "first_difference": comparison["first_difference"],
            "difference_count": len(comparison["differences"]),
            "production_encoder_hex": encoder_bytes.hex(),
            "production_encoder_sha256": hashlib.sha256(encoder_bytes).hexdigest(),
            "artifacts": f"{name}/",
        }
    except Exception as caught:
        error = f"{type(caught).__name__}: {caught}"
        write_json(case_dir / "failure.json", {"error": error})
        raise
    finally:
        tmux_prefix = ["-S", str(tmux_socket), "-f", "/dev/null"]
        # Stop tmux panes before removing their byte fixture or isolated socket root.
        if tmux_socket.exists():
            result = run.command(
                str(tmux_bin), tmux_prefix + ["kill-server"], f"tmux:{name}:cleanup",
                cwd=runtime_root, env=env, timeout=8,
            )
            cleanup.append({"operation": "tmux-kill-server", **command_record(tmux_prefix + ["kill-server"], result)})
        wez_cleanup_path = case_dir / "wezterm-cleanup.json"
        if wez_cleanup_path.exists():
            try:
                wez_cleanup = json.loads(wez_cleanup_path.read_text(encoding="utf-8"))
                cleanup.append({"operation": "wezterm-runtime-cleanup", "status": wez_cleanup.get("status")})
            except (OSError, json.JSONDecodeError) as caught:
                cleanup.append({"operation": "read-wezterm-cleanup", "error": str(caught)})
        else:
            cleanup.append({"operation": "wezterm-runtime-cleanup", "error": "cleanup receipt missing"})
        try:
            shutil.rmtree(runtime_root)
            cleanup.append({"operation": "remove-runtime-root", "ok": True})
        except FileNotFoundError:
            cleanup.append({"operation": "remove-runtime-root", "ok": True, "already_missing": True})
        except OSError as caught:
            cleanup.append({"operation": "remove-runtime-root", "error": str(caught)})
        wezterm_cleanup = None
        wez_cleanup_path = case_dir / "wezterm-cleanup.json"
        if wez_cleanup_path.exists():
            try:
                wezterm_cleanup = json.loads(wez_cleanup_path.read_text(encoding="utf-8"))
            except (OSError, json.JSONDecodeError) as caught:
                cleanup.append({"operation": "read-wezterm-cleanup-final", "error": str(caught)})
        cleanup_problem = any(
            "error" in item or (item.get("operation") == "tmux-kill-server" and item.get("returncode") != 0)
            for item in cleanup
        ) or (wezterm_cleanup is not None and wezterm_cleanup.get("status") != "complete")
        runtime_roots_cleaned = (
            bool(cleanup and cleanup[-1].get("ok"))
            and wezterm_cleanup is not None
            and wezterm_cleanup.get("status") == "complete"
        )
        write_json(case_dir / "cleanup.json", {
            "status": "cleanup_error" if cleanup_problem else ("failed" if error else "complete"),
            "error": error,
            "runtime_roots_cleaned": runtime_roots_cleaned,
            "steps": cleanup,
        })


def main() -> int:
    import argparse

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", required=True, type=pathlib.Path)
    parser.add_argument("--wezterm", required=True, type=pathlib.Path)
    parser.add_argument("--tmux", type=pathlib.Path, default=None)
    parser.add_argument("--artifacts", type=pathlib.Path, default=ARTIFACTS)
    parser.add_argument("--timeout-seconds", type=float, default=20)
    args = parser.parse_args()

    server_bin = args.server.resolve(strict=True)
    wezterm_bin = args.wezterm.resolve(strict=True)
    tmux_path = args.tmux or (pathlib.Path(shutil.which("tmux")) if shutil.which("tmux") else None)
    if tmux_path is None:
        raise ProbeError("tmux is unavailable")
    tmux_bin = tmux_path.resolve(strict=True)
    artifacts_root = args.artifacts.resolve()
    artifacts_root.mkdir(mode=0o700, parents=True, exist_ok=True)
    run_id = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ") + f"-{os.getpid()}-{uuid.uuid4().hex[:8]}"
    artifact_dir = artifacts_root / f"comparison-{run_id}"
    artifact_dir.mkdir(mode=0o700)
    build_root = RUNTIME_BASE / f"encoder-target-{run_id}"
    run = ProbeRun(artifact_dir, wezterm_bin, server_bin, tmux_bin)
    results: list[dict[str, object]] = []
    cases: list[dict[str, object]] = []
    failure: str | None = None
    status = "failed"
    main_cleanup: dict[str, object] = {"operation": "remove-encoder-target", "ok": False}
    RUNTIME_BASE.mkdir(mode=0o700, parents=True, exist_ok=True)
    try:
        versions = {}
        for label, binary in (("wezterm", wezterm_bin), ("wezterm_mux_server", server_bin), ("tmux", tmux_bin)):
            command = [str(binary), "--version"] if label != "tmux" else [str(binary), "-V"]
            result = subprocess.run(command, capture_output=True, timeout=10)
            versions[label] = command_record(command, result)
            if result.returncode != 0:
                raise ProbeError(f"version probe failed: {label}: {result.stderr.decode(errors='replace')}")
        write_json(artifact_dir / "versions.json", versions)
        encoder_binary = build_encoder(artifact_dir, build_root)
        encoder_run = subprocess.run([str(encoder_binary)], cwd=HERE, capture_output=True, timeout=10)
        write_json(artifact_dir / "encoder-cases-command.json", command_record([str(encoder_binary)], encoder_run))
        if encoder_run.returncode != 0:
            raise ProbeError("production encoder helper failed")
        cases = parse_encoder_output(encoder_run.stdout)
        (artifact_dir / "encoder-cases.tsv").write_bytes(encoder_run.stdout)
        write_json(artifact_dir / "encoder-cases.json", [
            {"name": case["name"], "width": case["width"], "height": case["height"],
             "bytes_hex": case["bytes"].hex(), "bytes_sha256": hashlib.sha256(case["bytes"]).hexdigest()}
            for case in cases
        ])

        for case in cases:
            results.append(compare_case(
                case, run, tmux_bin, wezterm_bin, server_bin, artifact_dir, args.timeout_seconds,
            ))
            write_json(artifact_dir / "comparison-results.json", results)
        status = "measured"
    except Exception as caught:
        failure = f"{type(caught).__name__}: {caught}"
        write_json(artifact_dir / "failure.json", {"error": failure})
        raise
    finally:
        try:
            shutil.rmtree(build_root)
            main_cleanup = {"operation": "remove-encoder-target", "ok": True}
        except FileNotFoundError:
            main_cleanup = {"operation": "remove-encoder-target", "ok": True, "already_missing": True}
        except OSError as caught:
            main_cleanup = {"operation": "remove-encoder-target", "error": str(caught)}
        differences = [item for item in results if not item["equal"]]
        write_json(artifact_dir / "run.json", {
            "run_id": run_id,
            "status": status,
            "failure": failure,
            "started_utc": run_id.split("-", 1)[0],
            "finished_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
            "os": platform.platform(),
            "python": sys.version,
            "wezterm_binary": str(wezterm_bin),
            "wezterm_server_binary": str(server_bin),
            "tmux_binary": str(tmux_bin),
            "tmux_scope": "12 isolated cases; each case gets a fresh tmux server/pane and fresh WezTerm mux server/pane",
            "scrollback_capacity": {"wezterm_rows": SCROLLBACK_LIMIT, "tmux_rows": TMUX_HISTORY_LIMIT},
            "case_count": len(results),
            "planned_case_count": len(cases),
            "measured_difference_count": len(differences),
            "results": results,
            "cleanup": main_cleanup,
            "runtime_roots_cleaned_per_case": all(
                json.loads((artifact_dir / str(item["name"]) / "cleanup.json").read_text()).get("runtime_roots_cleaned") is True
                for item in results
            ) if results else False,
        })
        write_json(artifact_dir / "commands.json", run.commands)
    print(json.dumps({
        "status": status,
        "artifact_dir": str(artifact_dir),
        "cases": len(results),
        "differences": sum(not bool(item["equal"]) for item in results),
    }, indent=2))
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:
        print(f"WezTerm/tmux comparison failed: {type(error).__name__}: {error}", file=sys.stderr)
        raise
