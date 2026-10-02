#!/usr/bin/env python3
"""Capture physical WezTerm rows from an isolated headless mux server."""

from __future__ import annotations

import argparse
import datetime as dt
import errno
import hashlib
import json
import os
import pathlib
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
import uuid


HERE = pathlib.Path(__file__).resolve().parent
CONFIG_TEMPLATE = HERE / "mux_config.lua"
DEFAULT_ARTIFACTS = HERE / "artifacts"
SCROLLBACK_CAPACITY = 200
ROWS = 10
COLS = 40


class ProbeError(RuntimeError):
    pass


def write_json(path: pathlib.Path, value: object) -> None:
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def read_json(path: pathlib.Path) -> dict[str, object]:
    return json.loads(path.read_text(encoding="utf-8"))


def known_sgr(parameters: str) -> bool:
    # The pinned approval modal uses reset + inverse for its selected action.
    if parameters in {"0", "0;1", "0;7", "39"}:
        return True
    match = re.fullmatch(r"38:2::([0-9]{1,3}):([0-9]{1,3}):([0-9]{1,3})", parameters)
    return match is not None and all(int(channel) <= 255 for channel in match.groups())


def parse_physical_rows(raw: bytes, cell_widths: dict[str, int] | None = None) -> list[str]:
    """Accept known rendition controls, verified text scalars, and CRLF rows."""
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as error:
        raise ProbeError(f"capture contains invalid UTF-8 at byte offset {error.start}") from error

    rows: list[str] = []
    current: list[str] = []
    index = 0
    while index < len(text):
        char = text[index]
        if char == "\x1b":
            if text.startswith("\x1b(B", index):
                # The capture renderer emits this known G0 ASCII designation.
                index += 3
                continue
            match = re.match(r"\x1b\[([0-9;:]+)m", text[index:])
            if match is None or not known_sgr(match.group(1)):
                context = text[index:index + 32]
                raise ProbeError(
                    f"capture contains an unsupported escape at offset {index}: {context!r}"
                )
            index += len(match.group(0))
            continue
        if char == "\r":
            if index + 1 >= len(text) or text[index + 1] != "\n":
                raise ProbeError(f"capture contains a bare carriage return at offset {index}")
            rows.append("".join(current))
            current.clear()
            index += 2
            continue
        if char == "\n":
            raise ProbeError(f"capture contains a bare line feed at offset {index}")
        if ord(char) < 0x20 or ord(char) == 0x7F:
            raise ProbeError(f"capture contains control byte 0x{ord(char):02x} at offset {index}")
        if ord(char) > 0x7F and (cell_widths is None or char not in cell_widths):
            raise ProbeError(f"capture contains a Unicode scalar without a verified cell width: U+{ord(char):04X}")
        current.append(char)
        index += 1

    if current:
        raise ProbeError("capture ended with an unterminated physical row")
    if not rows:
        raise ProbeError("capture contains no explicit CRLF physical rows")
    return rows


def command_record(command: list[str], result: subprocess.CompletedProcess[bytes]) -> dict[str, object]:
    return {
        "command": command,
        "returncode": result.returncode,
        "stdout": result.stdout.decode("utf-8", errors="replace"),
        "stderr": result.stderr.decode("utf-8", errors="replace"),
    }


def open_producer_fifo(path: pathlib.Path, deadline: float) -> int:
    fd: int | None = None
    while time.monotonic() < deadline:
        try:
            fd = os.open(path, os.O_WRONLY | os.O_NONBLOCK)
            break
        except OSError as error:
            if error.errno != errno.ENXIO:
                raise
            time.sleep(0.05)
    if fd is None:
        raise TimeoutError("the pane's FIFO reader did not become available")

    return fd


def write_fifo(fd: int, payload: bytes, deadline: float) -> None:
    written = 0
    while written < len(payload):
        try:
            count = os.write(fd, payload[written:])
            if count == 0:
                raise ProbeError("producer FIFO accepted a zero-length write")
            written += count
        except BlockingIOError:
            if time.monotonic() >= deadline:
                raise TimeoutError("producer FIFO remained full until the sync deadline")
            time.sleep(0.01)


def file_identity(path: pathlib.Path) -> tuple[int, int, int]:
    stat = path.stat()
    return (stat.st_ino, stat.st_mtime_ns, stat.st_size)


def collect_quiet_captures(
    snapshot_path: pathlib.Path,
    artifact_dir: pathlib.Path,
    stage: str,
    title_marker: str,
    prior_identity: tuple[int, int, int] | None,
    timeout_seconds: float,
    heartbeat_command: list[str],
    cwd: pathlib.Path,
    env: dict[str, str],
    pane_id: str,
    expected_geometry: tuple[int, int] | None = (COLS, ROWS),
) -> tuple[list[dict[str, object]], tuple[int, int, int]]:
    captures: list[dict[str, object]] = []
    events: list[dict[str, int]] = []
    heartbeat_records: list[dict[str, object]] = []
    identity = prior_identity
    signature: dict[str, object] | None = None
    deadline = time.monotonic() + timeout_seconds
    last_identity_change = time.monotonic()
    next_heartbeat = last_identity_change + 0.75
    while time.monotonic() < deadline and len(captures) < 3:
        try:
            before = file_identity(snapshot_path)
        except FileNotFoundError:
            time.sleep(0.025)
            continue
        if before == identity:
            if time.monotonic() >= next_heartbeat:
                result = subprocess.run(heartbeat_command, cwd=cwd, env=env, capture_output=True, timeout=5)
                heartbeat = command_record(heartbeat_command, result)
                heartbeat["observed_at_utc"] = dt.datetime.now(dt.timezone.utc).isoformat()
                heartbeat_records.append(heartbeat)
                write_json(artifact_dir / f"poll-rpc-{stage}.json", heartbeat_records)
                if result.returncode != 0:
                    raise ProbeError(f"read-only CLI poll failed during {stage} capture: {heartbeat}")
                panes = json.loads(result.stdout.decode("utf-8"))
                matching = [item for item in panes if str(item.get("pane_id")) == pane_id]
                if len(matching) != 1:
                    raise ProbeError(f"CLI poll found {len(matching)} panes for pane {pane_id}")
                size = matching[0].get("size", {})
                if expected_geometry is not None and (size.get("cols"), size.get("rows")) != expected_geometry:
                    raise ProbeError(f"CLI poll reported changed geometry during {stage}: {size}")
                if matching[0].get("title") != title_marker:
                    raise ProbeError(
                        f"CLI poll title differs from {stage} readiness marker: {matching[0].get('title')!r}"
                    )
                next_heartbeat = time.monotonic() + 0.75
            time.sleep(0.025)
            continue
        raw_snapshot = snapshot_path.read_bytes()
        after = file_identity(snapshot_path)
        if before != after:
            continue
        current = json.loads(raw_snapshot.decode("utf-8"))
        identity = after
        last_identity_change = time.monotonic()
        if current.get("pane_title") != title_marker:
            time.sleep(0.025)
            continue
        geometry = (current.get("columns"), current.get("viewport_rows"))
        if expected_geometry is not None and geometry != expected_geometry:
            raise ProbeError(
                f"{stage} capture reported wrong geometry: {geometry}"
            )
        current_signature = {key: value for key, value in current.items() if key != "generation"}
        if signature is not None and current_signature != signature:
            raise ProbeError(f"the {stage} quiet captures did not agree")
        signature = current_signature
        index = len(captures) + 1
        filename = f"snapshot-{stage}-{index:03d}"
        (artifact_dir / f"{filename}.json").write_bytes(raw_snapshot)
        (artifact_dir / f"{filename}.escapes").write_bytes(str(current["raw_escapes"]).encode("utf-8"))
        captures.append(current)
        events.append({
            "capture_index": index,
            "generation": int(current["generation"]),
            "inode": after[0],
            "mtime_ns": after[1],
            "size": after[2],
        })
        write_json(artifact_dir / f"capture-events-{stage}.json", events)
        next_heartbeat = last_identity_change + 0.75
    if len(captures) != 3:
        raise TimeoutError(f"only {len(captures)} distinct {stage} captures followed the title marker")
    return captures, identity


def row_matches(actual: str, expected: str) -> bool:
    if expected == "":
        return all(char == " " for char in actual)
    return actual.startswith(expected) and all(char == " " for char in actual[len(expected):])


def capture_parts(
    snapshot: dict[str, object],
    stage: str,
    *,
    expected_geometry: tuple[int, int] | None = None,
    expected_history_capacity: int | None = None,
    cell_widths: dict[str, int] | None = None,
) -> tuple[dict[str, int], list[str], list[str]]:
    dimensions = {
        "columns": int(snapshot["columns"]),
        "viewport_rows": int(snapshot["viewport_rows"]),
        "scrollback_rows": int(snapshot["scrollback_rows"]),
        "physical_top": int(snapshot["physical_top"]),
        "scrollback_top": int(snapshot["scrollback_top"]),
        "capture_top": int(snapshot["capture_top"]),
    }
    geometry = (dimensions["columns"], dimensions["viewport_rows"])
    if expected_geometry is not None and geometry != expected_geometry:
        raise ProbeError(f"{stage} capture reported wrong geometry: {dimensions}")
    if dimensions["columns"] < 1 or dimensions["viewport_rows"] < 1:
        raise ProbeError(f"{stage} capture reported non-positive geometry: {dimensions}")
    if dimensions["scrollback_rows"] < dimensions["viewport_rows"]:
        raise ProbeError(f"{stage} reports fewer total rows than viewport rows: {dimensions}")
    if dimensions["capture_top"] != dimensions["scrollback_top"]:
        raise ProbeError(f"{stage} capture start differs from earliest retained row: {dimensions}")
    history_count = dimensions["physical_top"] - dimensions["scrollback_top"]
    if history_count + dimensions["viewport_rows"] != dimensions["scrollback_rows"]:
        raise ProbeError(f"{stage} history/screen split is inconsistent: {dimensions}")
    if expected_history_capacity is not None and history_count != expected_history_capacity:
        raise ProbeError(f"{stage} retained {history_count} history rows; expected {expected_history_capacity}")
    rows = parse_physical_rows(str(snapshot["raw_escapes"]).encode("utf-8"), cell_widths)
    if len(rows) != dimensions["scrollback_rows"]:
        raise ProbeError(
            f"{stage} physical capture has {len(rows)} rows but dimensions report "
            f"{dimensions['scrollback_rows']}"
        )
    return dimensions, rows[:history_count], rows[history_count:]


def require_rows(actual: list[str], expected: list[str], label: str) -> None:
    if len(actual) != len(expected):
        raise ProbeError(f"{label} has {len(actual)} rows; expected {len(expected)}")
    for index, (actual_row, expected_row) in enumerate(zip(actual, expected), start=1):
        if not row_matches(actual_row, expected_row):
            raise ProbeError(
                f"{label} row {index} is {actual_row!r}; expected {expected_row!r} "
                "with optional trailing spaces only"
            )


def cursor_observation(
    snapshot: dict[str, object], dimensions: dict[str, int]
) -> tuple[dict[str, object], dict[str, object]]:
    visibility_value = str(snapshot["cursor_visibility"])
    match visibility_value:
        case "Visible":
            visible = True
        case "Hidden":
            visible = False
        case _:
            raise ProbeError(f"unsupported WezTerm cursor visibility value: {visibility_value!r}")

    vendor_cursor = {
        "x": int(snapshot["cursor_stable_x"]),
        "stable_y": int(snapshot["cursor_stable_y"]),
        "viewport_y": int(snapshot["cursor_stable_y"]) - dimensions["physical_top"],
        "shape": snapshot["cursor_shape"],
        "visibility": visibility_value,
    }
    neutral_cursor = {
        "x": vendor_cursor["x"],
        "y": vendor_cursor["viewport_y"],
        "visible": visible,
    }
    return neutral_cursor, vendor_cursor


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", required=True, type=pathlib.Path, help="pinned wezterm-mux-server binary")
    parser.add_argument("--wezterm", required=True, type=pathlib.Path, help="matching wezterm CLI binary")
    parser.add_argument("--artifacts", type=pathlib.Path, default=DEFAULT_ARTIFACTS)
    parser.add_argument("--timeout-seconds", type=float, default=30)
    args = parser.parse_args()

    server_bin = args.server.resolve(strict=True)
    wezterm_bin = args.wezterm.resolve(strict=True)
    if not CONFIG_TEMPLATE.is_file():
        raise ProbeError(f"missing config template: {CONFIG_TEMPLATE}")
    artifacts_root = args.artifacts.resolve()
    artifacts_root.mkdir(parents=True, exist_ok=True)
    run_id = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ") + f"-{os.getpid()}-{uuid.uuid4().hex[:8]}"
    artifact_dir = artifacts_root / run_id
    artifact_dir.mkdir(mode=0o700)

    runtime_base = pathlib.Path("/private/tmp/wezterm-headless-run")
    runtime_base.mkdir(mode=0o700, parents=True, exist_ok=True)
    runtime_root = pathlib.Path(tempfile.mkdtemp(prefix=f"fidelity-{run_id}-", dir=runtime_base))
    os.chmod(runtime_root, 0o700)
    (runtime_root / "home").mkdir(mode=0o700)
    (runtime_root / "config").mkdir(mode=0o700)
    (runtime_root / "run").mkdir(mode=0o700)
    (runtime_root / "cache").mkdir(mode=0o700)
    (runtime_root / "data").mkdir(mode=0o700)
    (runtime_root / "snapshots").mkdir(mode=0o700)
    fifo_path = runtime_root / "input.fifo"
    os.mkfifo(fifo_path, 0o600)

    socket_path = runtime_root / "wezterm.sock"
    config_path = runtime_root / "config" / "config.lua"
    config_path.write_text(CONFIG_TEMPLATE.read_text(encoding="utf-8"), encoding="utf-8")
    env = {
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        "HOME": str(runtime_root / "home"),
        "XDG_CONFIG_HOME": str(runtime_root / "home" / ".config"),
        "XDG_RUNTIME_DIR": str(runtime_root / "run"),
        "XDG_CACHE_HOME": str(runtime_root / "cache"),
        "XDG_DATA_HOME": str(runtime_root / "data"),
        "TMPDIR": str(runtime_root),
        "LC_ALL": "C.UTF-8",
        "LANG": "C.UTF-8",
        "TERM": "xterm-256color",
        "WEZTERM_CONFIG_FILE": str(config_path),
        "WEZTERM_CONFIG_DIR": str(runtime_root / "config"),
        "WEZTERM_UNIX_SOCKET": str(socket_path),
        "PLUTO_WEZTERM_ROOT": str(runtime_root),
        "PLUTO_WEZTERM_FIFO": str(fifo_path),
    }
    pathlib.Path(env["XDG_CONFIG_HOME"]).mkdir(mode=0o700)

    launch_command = [str(server_bin), "--config-file", str(config_path)]
    server_stdout_path = artifact_dir / "server.stdout"
    server_stderr_path = artifact_dir / "server.stderr"
    server_stdout = server_stdout_path.open("wb")
    server_stderr = server_stderr_path.open("wb")
    server: subprocess.Popen[bytes] | None = None
    producer_fd: int | None = None
    pane_id: str | None = None
    status = "failed"
    error_message: str | None = None
    cleanup_records: list[dict[str, object]] = []
    timeout_seconds = args.timeout_seconds
    deadline = time.monotonic() + timeout_seconds
    title_marker = f"PLUTO-FIDELITY-{run_id.upper()}"

    blank_history_rows = {50, 100}
    history_payload = "".join(
        ("" if number in blank_history_rows else f"HIST-{number:04d}") + "\r\n"
        for number in range(1, 216)
    )
    history_title = f"{title_marker}-HISTORY"
    history_payload += f"\x1b]0;{history_title}\x07"
    history_bytes = history_payload.encode("ascii")

    screen_title = f"{title_marker}-SCREEN"
    screen_parts = [f"\x1b[{row};1H\x1b[2K" for row in range(1, ROWS + 1)]
    screen_text = {
        1: "SCREEN-01",
        2: "SCREEN-02",
        4: "SCREEN-04",
        5: "SCREEN-05",
        6: "SCREEN-06",
        8: "SCREEN-08",
    }
    for row, value in screen_text.items():
        screen_parts.append(f"\x1b[{row};1H{value}")
    screen_parts.extend(("\x1b[4;8H", "\x1b[?25l", f"\x1b]0;{screen_title}\x07"))
    screen_bytes = "".join(screen_parts).encode("ascii")

    write_json(artifact_dir / "run.json", {
        "run_id": run_id,
        "status": status,
        "started_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
        "os": platform.platform(),
        "python": sys.version,
        "server_binary": str(server_bin),
        "wezterm_binary": str(wezterm_bin),
        "server_version_command": [str(server_bin), "--version"],
        "wezterm_version_command": [str(wezterm_bin), "--version"],
        "config": str(config_path),
        "config_contents": config_path.read_text(encoding="utf-8"),
        "runtime_root": str(runtime_root),
        "artifact_dir": str(artifact_dir),
        "locale": env["LC_ALL"],
        "environment": env,
        "launch_command": launch_command,
        "cwd": str(runtime_root),
        "geometry": {"columns": COLS, "rows": ROWS},
        "configured_scrollback_capacity": SCROLLBACK_CAPACITY,
        "readiness_markers": {"history": history_title, "screen": screen_title},
        "producer_files": ["producer-history.bin", "producer-screen.bin"],
        "producer_byte_counts": {"history": len(history_bytes), "screen": len(screen_bytes)},
        "producer_hex": {"history": history_bytes.hex(), "screen": screen_bytes.hex()},
        "synchronization": "each OSC title marker followed by three identical captures with distinct inode/mtime_ns/size; read-only CLI list polls after 750ms idle",
    })
    (artifact_dir / "producer-history.bin").write_bytes(history_bytes)
    (artifact_dir / "producer-screen.bin").write_bytes(screen_bytes)

    try:
        version_commands: dict[str, object] = {}
        for label, command in (
            ("server", [str(server_bin), "--version"]),
            ("wezterm", [str(wezterm_bin), "--version"]),
        ):
            result = subprocess.run(command, cwd=runtime_root, env=env, capture_output=True, timeout=10)
            version_commands[label] = command_record(command, result)
            if result.returncode != 0:
                raise ProbeError(f"{label} version command failed: {version_commands[label]}")
        write_json(artifact_dir / "versions.json", version_commands)

        server = subprocess.Popen(
            launch_command,
            cwd=runtime_root,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=server_stdout,
            stderr=server_stderr,
            start_new_session=True,
        )
        marker_path = runtime_root / "mux-startup.marker"
        pane_id_path = runtime_root / "pane-id.txt"
        while time.monotonic() < deadline:
            if server.poll() is not None:
                raise ProbeError(f"mux server exited during startup with status {server.returncode}")
            if marker_path.exists() and pane_id_path.exists():
                pane_id = pane_id_path.read_text(encoding="ascii").strip()
                break
            time.sleep(0.05)
        if pane_id is None:
            raise TimeoutError("mux-startup marker did not appear before the startup deadline")

        list_command = [
            str(wezterm_bin), "--config-file", str(config_path), "cli", "--prefer-mux",
            "--no-auto-start", "list", "--format", "json",
        ]
        listed = subprocess.run(list_command, cwd=runtime_root, env=env, capture_output=True, timeout=10)
        write_json(artifact_dir / "cli-list.json", command_record(list_command, listed))
        if listed.returncode != 0:
            raise ProbeError(f"wezterm cli list failed: {listed.stderr.decode(errors='replace')}")
        cli_panes = json.loads(listed.stdout.decode("utf-8"))
        matching_panes = [pane for pane in cli_panes if str(pane.get("pane_id")) == pane_id]
        if len(matching_panes) != 1:
            raise ProbeError(f"CLI listed {len(matching_panes)} panes for startup pane id {pane_id}")
        if (matching_panes[0].get("size", {}).get("cols"), matching_panes[0].get("size", {}).get("rows")) != (COLS, ROWS):
            raise ProbeError(f"CLI reported unexpected startup geometry for pane {pane_id}: {matching_panes[0].get('size')}")

        producer_fd = open_producer_fifo(fifo_path, deadline)
        snapshot_path = runtime_root / "snapshots" / "snapshot.json"

        write_fifo(producer_fd, history_bytes, deadline)
        history_captures, snapshot_identity = collect_quiet_captures(
            snapshot_path,
            artifact_dir,
            "history",
            history_title,
            None,
            timeout_seconds,
            list_command,
            runtime_root,
            env,
            pane_id,
        )
        history_snapshot = history_captures[-1]
        history_dimensions, history_rows, history_screen_rows = capture_parts(
            history_snapshot,
            "history",
            expected_geometry=(COLS, ROWS),
            expected_history_capacity=SCROLLBACK_CAPACITY,
        )
        expected_history = [
            "" if number in blank_history_rows else f"HIST-{number:04d}"
            for number in range(7, 207)
        ]
        expected_history_screen = [f"HIST-{number:04d}" for number in range(207, 216)] + [""]
        require_rows(history_rows, expected_history, "history fixture's retained history")
        require_rows(history_screen_rows, expected_history_screen, "history fixture's visible rows")

        write_fifo(producer_fd, screen_bytes, time.monotonic() + timeout_seconds)
        screen_captures, snapshot_identity = collect_quiet_captures(
            snapshot_path,
            artifact_dir,
            "screen",
            screen_title,
            snapshot_identity,
            timeout_seconds,
            list_command,
            runtime_root,
            env,
            pane_id,
        )
        snapshot = screen_captures[-1]
        dimensions, history_rows, screen_rows = capture_parts(
            snapshot,
            "screen",
            expected_geometry=(COLS, ROWS),
            expected_history_capacity=SCROLLBACK_CAPACITY,
        )
        if history_rows != capture_parts(history_snapshot, "history")[1]:
            raise ProbeError("row-local screen clearing changed retained history")
        require_rows(history_rows, expected_history, "final retained history")
        expected_screen = [
            "SCREEN-01", "SCREEN-02", "", "SCREEN-04", "SCREEN-05",
            "SCREEN-06", "", "SCREEN-08", "", "",
        ]
        require_rows(screen_rows, expected_screen, "final visible screen")

        neutral_cursor, cursor_vendor = cursor_observation(snapshot, dimensions)
        if neutral_cursor != {"x": 7, "y": 3, "visible": False} or cursor_vendor["shape"] != "Default":
            raise ProbeError(f"cursor observation did not preserve hidden state at (7,3): {cursor_vendor}")

        observation = {
            "geometry": {"columns": COLS, "rows": ROWS},
            "configured_scrollback_capacity": SCROLLBACK_CAPACITY,
            "scrollback_rows_including_viewport": dimensions["scrollback_rows"],
            "history_rows_retained": len(history_rows),
            "history_capacity_truncation": {
                "generated_physical_rows": 215,
                "configured_history_capacity": SCROLLBACK_CAPACITY,
                "retained_history_rows": len(history_rows),
                "first_generated_marker": "HIST-0001",
                "first_retained_row": history_rows[0],
                "last_retained_row": history_rows[-1],
                "expected_dropped_markers": [f"HIST-{number:04d}" for number in range(1, 7)],
                "retained_rows_exact": history_rows == expected_history,
                "interior_blank_history_rows": [
                    {"generated_row": number, "history_index": number - 7, "captured": history_rows[number - 7]}
                    for number in sorted(blank_history_rows)
                ],
            },
            "history_rows": history_rows,
            "screen_rows": screen_rows,
            "cursor": neutral_cursor,
            "vendor_diagnostics": {
                "dimensions": dimensions,
                "history_capture_dimensions": history_dimensions,
                "cursor": cursor_vendor,
                "capture_bounds": {
                    "capture_top": dimensions["capture_top"],
                    "scrollback_top": dimensions["scrollback_top"],
                    "physical_top": dimensions["physical_top"],
                },
            },
            "capture_events": {
                "history": json.loads((artifact_dir / "capture-events-history.json").read_text()),
                "screen": json.loads((artifact_dir / "capture-events-screen.json").read_text()),
            },
            "captures_agree": True,
            "raw_capture_files": [
                f"snapshot-{stage}-{index:03d}.escapes"
                for stage in ("history", "screen")
                for index in range(1, 4)
            ],
            "lossy_get_lines_as_text": snapshot["lossy_text"],
            "raw_capture_sha256": hashlib.sha256(str(snapshot["raw_escapes"]).encode("ascii")).hexdigest(),
        }
        if observation["cursor"] != {"x": 7, "y": 3, "visible": False}:
            raise ProbeError(f"emitted neutral cursor differs from the fixture state: {observation['cursor']}")
        write_json(artifact_dir / "observation.json", observation)
        status = "fidelity_passed"
    except Exception as error:  # Preserve evidence and diagnostics for every failure path.
        error_message = f"{type(error).__name__}: {error}"
        current_snapshot_path = runtime_root / "snapshot.json"
        if current_snapshot_path.exists():
            try:
                current_snapshot = current_snapshot_path.read_bytes()
                (artifact_dir / "last_snapshot.json").write_bytes(current_snapshot)
                snapshot_value = json.loads(current_snapshot.decode("utf-8"))
                (artifact_dir / "last_snapshot.escapes").write_bytes(
                    str(snapshot_value["raw_escapes"]).encode("ascii")
                )
            except Exception as snapshot_error:
                cleanup_records.append({"operation": "preserve_last_snapshot", "error": str(snapshot_error)})
        raise
    finally:
        if server is not None and server.poll() is None and pane_id is not None:
            kill_command = [
                str(wezterm_bin), "--config-file", str(config_path), "cli", "--prefer-mux",
                "--no-auto-start", "kill-pane", "--pane-id", pane_id,
            ]
            try:
                killed = subprocess.run(kill_command, cwd=runtime_root, env=env, capture_output=True, timeout=5)
                cleanup_records.append({"operation": "kill_experiment_pane", **command_record(kill_command, killed)})
            except Exception as error:
                cleanup_records.append({"operation": "kill_experiment_pane", "error": str(error)})
        if producer_fd is not None:
            try:
                os.close(producer_fd)
            except OSError as error:
                cleanup_records.append({"operation": "close_producer_fifo", "error": str(error)})
        if server is not None and server.poll() is None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait(timeout=5)
        server_stdout.close()
        server_stderr.close()
        (artifact_dir / "server.stdout").write_bytes(server_stdout_path.read_bytes())
        (artifact_dir / "server.stderr").write_bytes(server_stderr_path.read_bytes())
        shutil.rmtree(runtime_root, ignore_errors=False)
        final_record = read_json(artifact_dir / "run.json")
        final_record["status"] = status
        final_record["finished_utc"] = dt.datetime.now(dt.timezone.utc).isoformat()
        final_record["failure"] = error_message
        final_record["cleanup"] = cleanup_records
        final_record["runtime_root_cleaned"] = True
        write_json(artifact_dir / "run.json", final_record)

    print(json.dumps({"status": status, "artifact_dir": str(artifact_dir)}, indent=2))
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:
        print(f"wezterm fidelity probe failed: {type(error).__name__}: {error}", file=sys.stderr)
        raise
