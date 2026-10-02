#!/usr/bin/env python3
"""Exercise split-pane resize and reflow in an isolated WezTerm mux server."""

from __future__ import annotations

import datetime as dt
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
from collections import Counter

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
CONFIG_TEMPLATE = HERE / "resize_config.lua"
ARTIFACTS = HERE / "artifacts"
ENVELOPE = (81, 21)
BASELINE = (40, 10)
SCROLLBACK_CAPACITY = 200
WORKSPACE_PREFIX = "pluto-wezterm-resize-"


def make_seed() -> tuple[bytes, list[str]]:
    alphabet = "abcdefghijklmnopqrstuvwxyz"
    logical_lines = []
    producer = []
    for number in range(1, 25):
        body = "".join(alphabet[(number + offset) % len(alphabet)] for offset in range(70))
        line = f"L{number:03d}:{body}"
        if len(line) != 75:
            raise AssertionError(f"unexpected seed line length: {len(line)}")
        logical_lines.append(line)
        producer.append(line + "\r\n")
    return "".join(producer).encode("ascii"), logical_lines


def markers_in(rows: list[str]) -> list[str]:
    return [marker for row in rows for marker in re.findall(r"L[0-9]{3}", row)]


def list_command(wezterm_bin: pathlib.Path, config_path: pathlib.Path) -> list[str]:
    return [
        str(wezterm_bin), "--config-file", str(config_path), "cli", "--prefer-mux",
        "--no-auto-start", "list", "--format", "json",
    ]


def main() -> int:
    import argparse

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", required=True, type=pathlib.Path)
    parser.add_argument("--wezterm", required=True, type=pathlib.Path)
    parser.add_argument("--artifacts", type=pathlib.Path, default=ARTIFACTS)
    parser.add_argument("--timeout-seconds", type=float, default=30)
    args = parser.parse_args()

    server_bin = args.server.resolve(strict=True)
    wezterm_bin = args.wezterm.resolve(strict=True)
    artifacts_root = args.artifacts.resolve()
    artifacts_root.mkdir(parents=True, exist_ok=True)
    run_id = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ") + f"-{os.getpid()}-{uuid.uuid4().hex[:8]}"
    artifact_dir = artifacts_root / run_id
    artifact_dir.mkdir(mode=0o700)
    workspace = WORKSPACE_PREFIX + run_id.lower()

    runtime_base = pathlib.Path("/private/tmp/wezterm-headless-run")
    runtime_base.mkdir(mode=0o700, parents=True, exist_ok=True)
    runtime_root = pathlib.Path(tempfile.mkdtemp(prefix=f"resize-{run_id}-", dir=runtime_base))
    os.chmod(runtime_root, 0o700)
    for name in ("home", "config", "run", "cache", "data", "snapshots"):
        (runtime_root / name).mkdir(mode=0o700)
    fifo_path = runtime_root / "input.fifo"
    os.mkfifo(fifo_path, 0o600)

    config_path = runtime_root / "config" / "config.lua"
    config_contents = CONFIG_TEMPLATE.read_text(encoding="utf-8")
    config_path.write_text(config_contents, encoding="utf-8")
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
        "WEZTERM_UNIX_SOCKET": str(runtime_root / "wezterm.sock"),
        "PLUTO_WEZTERM_ROOT": str(runtime_root),
        "PLUTO_WEZTERM_FIFO": str(fifo_path),
        "PLUTO_WEZTERM_WORKSPACE": workspace,
    }
    pathlib.Path(env["XDG_CONFIG_HOME"]).mkdir(mode=0o700)

    launch_command = [str(server_bin), "--config-file", str(config_path)]
    server_stdout_path = artifact_dir / "server.stdout"
    server_stderr_path = artifact_dir / "server.stderr"
    server_stdout = server_stdout_path.open("wb")
    server_stderr = server_stderr_path.open("wb")
    server: subprocess.Popen[bytes] | None = None
    producer_fd: int | None = None
    status = "failed"
    failure: str | None = None
    commands: list[dict[str, object]] = []
    cleanup: list[dict[str, object]] = []
    pane_ids: dict[str, object] | None = None
    latest_snapshot_path = runtime_root / "snapshots" / "snapshot.json"
    last_capture_identity: tuple[int, int, int] | None = None
    timeout_seconds = args.timeout_seconds

    seed_bytes, logical_lines = make_seed()
    expected_content = "".join(logical_lines)
    markers_expected = [f"L{number:03d}" for number in range(1, 25)]
    seed_title = f"PLUTO-RESIZE-{run_id.upper()}-SEEDED"
    seed_bytes += f"\x1b[?25l\x1b]0;{seed_title}\x07".encode("ascii")
    (artifact_dir / "producer-seed.bin").write_bytes(seed_bytes)
    write_json(artifact_dir / "seed.json", {
        "logical_lines": logical_lines,
        "line_count": len(logical_lines),
        "line_width": len(logical_lines[0]),
        "expected_concatenated_content_sha256": hashlib.sha256(expected_content.encode("ascii")).hexdigest(),
        "expected_markers": markers_expected,
        "producer_bytes": len(seed_bytes),
        "producer_hex": seed_bytes.hex(),
    })

    run_record: dict[str, object] = {
        "run_id": run_id,
        "status": status,
        "started_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
        "os": platform.platform(),
        "python": sys.version,
        "server_binary": str(server_bin),
        "wezterm_binary": str(wezterm_bin),
        "config_path": str(config_path),
        "config_contents": config_contents,
        "runtime_root": str(runtime_root),
        "artifact_dir": str(artifact_dir),
        "launch_command": launch_command,
        "cwd": str(runtime_root),
        "locale": env["LC_ALL"],
        "environment": env,
        "workspace": workspace,
        "envelope": {"columns": ENVELOPE[0], "rows": ENVELOPE[1]},
        "target_before_seed": {"columns": BASELINE[0], "rows": BASELINE[1], "position": [0, 0]},
        "scrollback_capacity": SCROLLBACK_CAPACITY,
        "resize_scope": "split-pane target within fixed 81x21 tab envelope; whole-tab resize is not exercised",
        "resize_cli_contract": "adjust-pane-size --pane-id ID --amount N Direction; Left/Up shrink, Right/Down grow",
        "split_api_contract": "MuxPane:split; direction Right/Bottom; size greater than 1 selects exact cells",
        "synchronization": "OSC title marker followed by three agreeing raw captures with distinct inode/mtime_ns/size",
    }
    write_json(artifact_dir / "run.json", run_record)

    def run_logged(command: list[str], label: str, timeout: float = 10) -> subprocess.CompletedProcess[bytes]:
        result = subprocess.run(command, cwd=runtime_root, env=env, capture_output=True, timeout=timeout)
        record = command_record(command, result)
        record["label"] = label
        record["observed_at_utc"] = dt.datetime.now(dt.timezone.utc).isoformat()
        commands.append(record)
        write_json(artifact_dir / "commands.json", commands)
        return result

    def fetch_layout(label: str, expected_target: tuple[int, int] | None) -> list[dict[str, object]]:
        command = list_command(wezterm_bin, config_path)
        result = run_logged(command, f"{label}:list")
        if result.returncode != 0:
            raise ProbeError(f"CLI list failed during {label}: {result.stderr.decode(errors='replace')}")
        panes = json.loads(result.stdout.decode("utf-8"))
        (artifact_dir / f"cli-list-{label}.json").write_bytes(result.stdout)
        if pane_ids is None:
            return panes
        if expected_target is None:
            raise AssertionError("expected target geometry must be supplied after pane startup")
        by_id = {str(item.get("pane_id")): item for item in panes}
        expected_layout = {
            str(pane_ids["target_pane_id"]): (expected_target[0], expected_target[1], 0, 0),
            str(pane_ids["right_pane_id"]): (
                ENVELOPE[0] - expected_target[0] - 1,
                ENVELOPE[1],
                expected_target[0] + 1,
                0,
            ),
            str(pane_ids["bottom_pane_id"]): (
                expected_target[0],
                ENVELOPE[1] - expected_target[1] - 1,
                0,
                expected_target[1] + 1,
            ),
        }
        for pane_id, (cols, rows, left, top) in expected_layout.items():
            pane = by_id.get(pane_id)
            if pane is None:
                raise ProbeError(f"CLI list omitted experiment pane {pane_id} during {label}")
            size = pane.get("size", {})
            observed = (size.get("cols"), size.get("rows"), pane.get("left_col"), pane.get("top_row"))
            if observed != (cols, rows, left, top):
                raise ProbeError(
                    f"{label} pane {pane_id} layout is {observed}; "
                    f"expected {(cols, rows, left, top)}"
                )
        return panes

    def emit_resize_marker(label: str) -> str:
        marker = f"PLUTO-RESIZE-{run_id.upper()}-{label.upper().replace('-', '_')}"
        marker_bytes = f"\x1b]0;{marker}\x07".encode("ascii")
        (artifact_dir / f"producer-marker-{label}.bin").write_bytes(marker_bytes)
        write_fifo(producer_fd, marker_bytes, time.monotonic() + timeout_seconds)
        return marker

    def checkpoint(label: str, expected: tuple[int, int], marker: str) -> tuple[dict[str, object], tuple[int, int, int]]:
        nonlocal last_capture_identity
        captures, identity = collect_quiet_captures(
            latest_snapshot_path,
            artifact_dir,
            label,
            marker,
            last_capture_identity,
            timeout_seconds,
            list_command(wezterm_bin, config_path),
            runtime_root,
            env,
            str(pane_ids["target_pane_id"]),
            expected_geometry=expected,
        )
        last_capture_identity = identity
        snapshot = captures[-1]
        dimensions, history_rows, screen_rows = capture_parts(snapshot, label, expected_geometry=expected)
        rows = history_rows + screen_rows
        content = "".join(row.rstrip(" ") for row in rows)
        if label == "seed-a-40x10" and not (1 <= len(history_rows) < SCROLLBACK_CAPACITY):
            raise ProbeError(
                f"baseline seed retained {len(history_rows)} history rows; expected a nonempty count below "
                f"the {SCROLLBACK_CAPACITY}-row capacity"
            )
        marker_order = markers_in(rows)
        marker_counts = Counter(marker_order)
        expected_counts = Counter(markers_expected)
        missing_markers = {
            marker: count - marker_counts[marker]
            for marker, count in expected_counts.items()
            if marker_counts[marker] < count
        }
        duplicate_markers = {
            marker: count - expected_counts[marker]
            for marker, count in marker_counts.items()
            if count > expected_counts[marker]
        }
        unexpected_markers = sorted(set(marker_counts) - set(expected_counts))
        cursor, cursor_vendor = cursor_observation(snapshot, dimensions)
        if cursor["visible"] is not False:
            raise ProbeError(f"{label} cursor unexpectedly became visible: {cursor_vendor}")
        if not (0 <= int(cursor["x"]) < expected[0] and 0 <= int(cursor["y"]) < expected[1]):
            raise ProbeError(f"{label} cursor is outside its viewport: {cursor}")
        observation = {
            "checkpoint": label,
            "geometry": {"columns": expected[0], "rows": expected[1]},
            "dimensions": dimensions,
            "history_rows": history_rows,
            "screen_rows": screen_rows,
            "history_row_count": len(history_rows),
            "screen_row_count": len(screen_rows),
            "logical_content_sha256": hashlib.sha256(content.encode("ascii")).hexdigest(),
            "logical_content_cells": len(content),
            "expected_logical_content_sha256": hashlib.sha256(expected_content.encode("ascii")).hexdigest(),
            "logical_content_matches_seed": content == expected_content,
            "markers_in_history": markers_in(history_rows),
            "markers_on_screen": markers_in(screen_rows),
            "marker_order": marker_order,
            "marker_order_preserved": marker_order == markers_expected,
            "missing_markers": missing_markers,
            "duplicate_markers": duplicate_markers,
            "unexpected_markers": unexpected_markers,
            "neutral_cursor": cursor,
            "vendor_cursor": cursor_vendor,
            "pane_title": snapshot["pane_title"],
            "raw_capture_sha256": hashlib.sha256(str(snapshot["raw_escapes"]).encode("ascii")).hexdigest(),
            "raw_capture_file": f"snapshot-{label}-003.escapes",
            "capture_events": json.loads((artifact_dir / f"capture-events-{label}.json").read_text()),
            "captures_agree": True,
        }
        write_json(artifact_dir / f"observation-{label}.json", observation)
        return observation, identity

    geometry_steps: list[dict[str, object]] = []
    try:
        versions: dict[str, object] = {}
        for label, command in (
            ("server", [str(server_bin), "--version"]),
            ("wezterm", [str(wezterm_bin), "--version"]),
            ("adjust_pane_size_help", [str(wezterm_bin), "cli", "adjust-pane-size", "--help"]),
            ("split_pane_help", [str(wezterm_bin), "cli", "split-pane", "--help"]),
        ):
            result = subprocess.run(command, cwd=runtime_root, env=env, capture_output=True, timeout=10)
            versions[label] = command_record(command, result)
            if result.returncode != 0:
                raise ProbeError(f"{label} command failed: {versions[label]}")
        write_json(artifact_dir / "versions-and-cli-help.json", versions)

        server = subprocess.Popen(
            launch_command,
            cwd=runtime_root,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=server_stdout,
            stderr=server_stderr,
            start_new_session=True,
        )
        startup_deadline = time.monotonic() + timeout_seconds
        while time.monotonic() < startup_deadline:
            if server.poll() is not None:
                raise ProbeError(f"mux server exited during startup with status {server.returncode}")
            if (runtime_root / "mux-startup.marker").exists() and (runtime_root / "pane-ids.json").exists():
                pane_ids = json.loads((runtime_root / "pane-ids.json").read_text(encoding="utf-8"))
                break
            time.sleep(0.05)
        if pane_ids is None:
            raise TimeoutError("mux-startup did not create the split pane envelope")
        write_json(artifact_dir / "pane-ids.json", pane_ids)

        producer_fd = open_producer_fifo(fifo_path, startup_deadline)
        layout = fetch_layout("before-seed", BASELINE)
        write_json(artifact_dir / "cli-list-before-seed-parsed.json", layout)
        initial_captures, last_capture_identity = collect_quiet_captures(
            latest_snapshot_path,
            artifact_dir,
            "preseed",
            "cat",
            None,
            timeout_seconds,
            list_command(wezterm_bin, config_path),
            runtime_root,
            env,
            str(pane_ids["target_pane_id"]),
            expected_geometry=BASELINE,
        )
        empty_dims, empty_history, empty_screen = capture_parts(
            initial_captures[-1], "preseed", expected_geometry=BASELINE
        )
        if empty_history or len(empty_screen) != BASELINE[1] or any(row.strip(" ") for row in empty_screen):
            raise ProbeError("target pane was not an empty 40x10 grid before seed output")
        preseed_observation = {
            "geometry": {"columns": BASELINE[0], "rows": BASELINE[1]},
            "dimensions": empty_dims,
            "history_rows": empty_history,
            "screen_rows": empty_screen,
            "captures_agree": True,
            "capture_events": json.loads((artifact_dir / "capture-events-preseed.json").read_text()),
        }
        write_json(artifact_dir / "observation-preseed.json", preseed_observation)
        geometry_steps.append({"label": "before-seed", "geometry": [40, 10], "target_position": [0, 0]})

        write_fifo(producer_fd, seed_bytes, time.monotonic() + timeout_seconds)
        seed_observation, last_capture_identity = checkpoint("seed-a-40x10", BASELINE, seed_title)
        geometry_steps.append({"label": "seed-a-40x10", "geometry": [40, 10], "target_position": [0, 0], "history_rows": seed_observation["history_row_count"]})

        resize_steps = [
            ("shrink-width-32x10", "Left", 8, (32, 10)),
            ("shrink-height-32x7", "Up", 3, (32, 7)),
            ("grow-width-40x7", "Right", 8, (40, 7)),
            ("grow-height-40x10", "Down", 3, (40, 10)),
            ("height-only-shrink-40x7", "Up", 3, (40, 7)),
            ("height-only-grow-40x10", "Down", 3, (40, 10)),
        ]
        observations: dict[str, dict[str, object]] = {"seed-a-40x10": seed_observation}
        for label, direction, amount, expected in resize_steps:
            command = [
                str(wezterm_bin), "--config-file", str(config_path), "cli", "--prefer-mux",
                "--no-auto-start", "adjust-pane-size", "--pane-id", str(pane_ids["target_pane_id"]),
                "--amount", str(amount), direction,
            ]
            result = run_logged(command, f"{label}:adjust-pane-size", timeout=15)
            if result.returncode != 0:
                raise ProbeError(f"adjust-pane-size failed for {label}: {result.stderr.decode(errors='replace')}")
            fetch_layout(label, expected)
            marker = emit_resize_marker(label)
            observation, last_capture_identity = checkpoint(label, expected, marker)
            observations[label] = observation
            geometry_steps.append({
                "label": label,
                "direction": direction,
                "amount": amount,
                "geometry": [expected[0], expected[1]],
                "target_position": [0, 0],
                "history_rows": observation["history_row_count"],
                "markers_preserved": observation["marker_order"] == markers_expected,
                "logical_content_matches_seed": observation["logical_content_matches_seed"],
                "missing_markers": observation["missing_markers"],
                "duplicate_markers": observation["duplicate_markers"],
            })

        initial_a = observations["seed-a-40x10"]
        return_a = observations["grow-height-40x10"]
        height_a = observations["height-only-grow-40x10"]
        results = {
            "outcome": "resize_observed",
            "fixed_tab_envelope": {"columns": ENVELOPE[0], "rows": ENVELOPE[1]},
            "target_initial_geometry": [40, 10],
            "target_initial_position": [0, 0],
            "geometry_steps": geometry_steps,
            "a_b_a": {
                "geometries": [[40, 10], [32, 7], [40, 10]],
                "history_rows": [
                    initial_a["history_row_count"],
                    observations["shrink-height-32x7"]["history_row_count"],
                    return_a["history_row_count"],
                ],
                "markers_preserved_each_step": all(
                    observations[label]["marker_order"] == markers_expected
                    for label in ("seed-a-40x10", "shrink-height-32x7", "grow-height-40x10")
                ),
                "returned_physical_rows_equal_initial": (
                    initial_a["history_rows"] == return_a["history_rows"]
                    and initial_a["screen_rows"] == return_a["screen_rows"]
                ),
                "returned_cursor_equal_initial": initial_a["neutral_cursor"] == return_a["neutral_cursor"],
            },
            "height_only_a_b_a": {
                "start_checkpoint": "grow-height-40x10",
                "geometries": [[40, 10], [40, 7], [40, 10]],
                "history_rows": [
                    return_a["history_row_count"],
                    observations["height-only-shrink-40x7"]["history_row_count"],
                    height_a["history_row_count"],
                ],
                "markers_preserved_each_step": all(
                    observations[label]["marker_order"] == markers_expected
                    for label in ("grow-height-40x10", "height-only-shrink-40x7", "height-only-grow-40x10")
                ),
                "returned_physical_rows_equal_start": (
                    return_a["history_rows"] == height_a["history_rows"]
                    and return_a["screen_rows"] == height_a["screen_rows"]
                ),
                "returned_cursor_equal_start": return_a["neutral_cursor"] == height_a["neutral_cursor"],
            },
            "observations": {label: f"observation-{label}.json" for label in observations},
        }
        write_json(artifact_dir / "resize-results.json", results)
        status = "resize_passed"
    except Exception as error:
        failure = f"{type(error).__name__}: {error}"
        if latest_snapshot_path.exists():
            try:
                raw_snapshot = latest_snapshot_path.read_bytes()
                (artifact_dir / "last_snapshot.json").write_bytes(raw_snapshot)
                value = json.loads(raw_snapshot.decode("utf-8"))
                (artifact_dir / "last_snapshot.escapes").write_bytes(str(value["raw_escapes"]).encode("ascii"))
            except Exception as snapshot_error:
                cleanup.append({"operation": "preserve_last_snapshot", "error": str(snapshot_error)})
        raise
    finally:
        if server is not None and server.poll() is None:
            try:
                panes_result = subprocess.run(
                    list_command(wezterm_bin, config_path),
                    cwd=runtime_root,
                    env=env,
                    capture_output=True,
                    timeout=5,
                )
                cleanup.append({"operation": "list_experiment_panes", **command_record(list_command(wezterm_bin, config_path), panes_result)})
                if panes_result.returncode == 0:
                    for pane in json.loads(panes_result.stdout.decode("utf-8")):
                        if pane.get("workspace") != workspace:
                            continue
                        kill_command = [
                            str(wezterm_bin), "--config-file", str(config_path), "cli", "--prefer-mux",
                            "--no-auto-start", "kill-pane", "--pane-id", str(pane["pane_id"]),
                        ]
                        try:
                            killed = subprocess.run(kill_command, cwd=runtime_root, env=env, capture_output=True, timeout=5)
                            cleanup.append({"operation": "kill_experiment_pane", **command_record(kill_command, killed)})
                        except Exception as cleanup_error:
                            cleanup.append({"operation": "kill_experiment_pane", "error": str(cleanup_error)})
            except Exception as cleanup_error:
                cleanup.append({"operation": "list_experiment_panes", "error": str(cleanup_error)})
        if producer_fd is not None:
            try:
                os.close(producer_fd)
            except OSError as cleanup_error:
                cleanup.append({"operation": "close_producer_fifo", "error": str(cleanup_error)})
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
        run_record["status"] = status
        run_record["finished_utc"] = dt.datetime.now(dt.timezone.utc).isoformat()
        run_record["failure"] = failure
        run_record["cleanup"] = cleanup
        run_record["runtime_root_cleaned"] = True
        write_json(artifact_dir / "run.json", run_record)

    print(json.dumps({"status": status, "artifact_dir": str(artifact_dir)}, indent=2))
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:
        print(f"wezterm resize probe failed: {type(error).__name__}: {error}", file=sys.stderr)
        raise
