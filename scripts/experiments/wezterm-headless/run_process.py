#!/usr/bin/env python3
"""Drive Pluto through a pinned headless WezTerm process and local SSE model."""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import http.server
import json
import os
import pathlib
import platform
import re
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import textwrap
import time
import uuid
from typing import Any

import run_comparison
import run_fidelity


HERE = pathlib.Path(__file__).resolve().parent
PINNED_VERSION = "20240203-110809-5046fc22"
DEFAULT_ARTIFACTS = HERE / "artifacts" / "process-development"
RUNTIME_BASE = pathlib.Path("/private/tmp/wezterm-process-run")
POLL_SECONDS = 0.04
DEFAULT_TIMEOUT = 45.0
# Finite widths measured with unparked native glyph probes at the pinned release.
CELL_WIDTHS = {
    "·": 1, "↑": 1, "↓": 1, "─": 1, "│": 1, "╭": 1, "╮": 1,
    "╯": 1, "╰": 1, "✨": 2, "❯": 1, "◇": 1, "◈": 1, "◆": 1,
    # Wider-panel and tool glyph widths have direct native cursor receipts under artifacts/cancellation-tool-glyphs.
    "▸": 1, "├": 1, "┬": 1, "╷": 1, "╵": 1,
    "•": 1, "✓": 1, "✗": 1, "⊘": 1, "→": 1, "…": 1, "↵": 1,
    "⠋": 1, "⠙": 1, "⠹": 1, "⠸": 1, "⠼": 1, "⠴": 1,
    "⠦": 1, "⠧": 1, "⠇": 1, "⠏": 1,
}
ACTIVITY_MARKERS = ("◇ writing", "◈ writing", "◆ writing")


class ProbeError(RuntimeError):
    pass


class SnapshotRace(ProbeError):
    pass


def write_json(path: pathlib.Path, value: object) -> None:
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def command_record(command: list[str], result: subprocess.CompletedProcess[bytes]) -> dict[str, object]:
    return {
        "command": command,
        "returncode": result.returncode,
        "stdout": result.stdout.decode("utf-8", errors="replace"),
        "stderr": result.stderr.decode("utf-8", errors="replace"),
    }


def proc_env(runtime: pathlib.Path, config_path: pathlib.Path) -> dict[str, str]:
    root = str(runtime)
    home = runtime / "home"
    return {
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin",
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_DATA_HOME": str(runtime / "data"),
        "XDG_STATE_HOME": str(runtime / "state"),
        "XDG_CACHE_HOME": str(runtime / "cache"),
        "XDG_RUNTIME_DIR": str(runtime / "run"),
        "TMPDIR": root,
        "LC_ALL": "C.UTF-8",
        "LANG": "C.UTF-8",
        "TERM": "xterm-256color",
        "WEZTERM_CONFIG_FILE": str(config_path),
        "WEZTERM_CONFIG_DIR": str(config_path.parent),
        "WEZTERM_UNIX_SOCKET": str(runtime / "wezterm.sock"),
        "PLUTO_PROCESS_ROOT": root,
        "PLUTO_PROCESS_WORKSPACE": str(runtime / "workspace"),
        "PLUTO_PROCESS_HOME": str(home),
        "PLUTO_PROCESS_XDG_CONFIG": str(home / ".config"),
        "PLUTO_PROCESS_XDG_DATA": str(runtime / "data"),
        "PLUTO_PROCESS_XDG_STATE": str(runtime / "state"),
        "PLUTO_PROCESS_XDG_CACHE": str(runtime / "cache"),
        "PLUTO_PROCESS_XDG_RUNTIME": str(runtime / "run"),
        "PLUTO_PROCESS_PYTHON": sys.executable,
    }


class LocalModel:
    """Three private responses; the second remains open until resize checks finish."""

    def __init__(self, artifact_dir: pathlib.Path):
        self.artifact_dir = artifact_dir
        self.lock = threading.Lock()
        self.requests: list[dict[str, object]] = []
        self.completed: set[int] = set()
        self.second_started = threading.Event()
        self.release_second = threading.Event()
        self.errors: list[str] = []
        owner = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, _format: str, *args: object) -> None:
                # The base class logs successful request paths as well as failures.
                # The receipt records parsed payloads without leaking wire headers.
                return None

            def do_GET(self) -> None:  # noqa: N802 - stdlib callback name
                owner.fail(f"unexpected model GET {self.path!r}")
                self.send_error(404)

            def do_POST(self) -> None:  # noqa: N802 - stdlib callback name
                length_text = self.headers.get("Content-Length")
                if length_text is None:
                    owner.fail("model request omitted Content-Length")
                    self.send_error(411)
                    return
                try:
                    payload = json.loads(self.rfile.read(int(length_text)))
                except (ValueError, json.JSONDecodeError) as error:
                    owner.fail(f"model request body was invalid JSON: {error}")
                    self.send_error(400)
                    return
                auth = self.headers.get("Authorization", "")
                with owner.lock:
                    request_id = len(owner.requests) + 1
                    record = {
                        "index": request_id,
                        "method": self.command,
                        "path": self.path,
                        "model": payload.get("model"),
                        "stream": payload.get("stream"),
                        "user_messages": [
                            message.get("content") for message in payload.get("messages", [])
                            if message.get("role") == "user"
                        ],
                        "message_roles": [
                            message.get("role") for message in payload.get("messages", [])
                        ],
                        "authorization_present": bool(auth),
                        "authorization_matches_synthetic": auth == "Bearer synthetic-process-fixture-key",
                        "received_at_monotonic": time.monotonic(),
                    }
                    owner.requests.append(record)
                    owner.flush_requests()
                if self.path != "/v1/chat/completions" or payload.get("stream") is not True:
                    owner.fail(f"unexpected request route/stream mode: {self.path!r}, {payload.get('stream')!r}")
                    self.send_error(404)
                    return
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.send_header("Connection", "close")
                self.end_headers()
                self.close_connection = True
                try:
                    self.wfile.write(owner.frame(request_id, {"role": "assistant"}, None))
                    self.wfile.flush()
                    if request_id == 1:
                        for line in owner.first_answer().splitlines(keepends=True):
                            self.wfile.write(owner.frame(request_id, {"content": line}, None))
                            self.wfile.flush()
                    elif request_id == 2:
                        self.wfile.write(owner.frame(request_id, {"content": "SECOND-HELD-PREFIX stream remains open"}, None))
                        self.wfile.flush()
                        owner.second_started.set()
                        if not owner.release_second.wait(360):
                            owner.fail("second SSE response was not released before timeout")
                            return
                        self.wfile.write(owner.frame(request_id, {"content": " SECOND-HELD-SUFFIX"}, None))
                        self.wfile.flush()
                    elif request_id == 3:
                        self.wfile.write(owner.frame(request_id, {"content": "THIRD-ANSWER-SENTINEL"}, None))
                        self.wfile.flush()
                    else:
                        owner.fail(f"unexpected extra model request #{request_id}")
                        return
                    self.wfile.write(owner.frame(request_id, {}, "stop"))
                    self.wfile.write(b"data: [DONE]\n\n")
                    self.wfile.flush()
                    with owner.lock:
                        owner.completed.add(request_id)
                        owner.flush_requests()
                except (BrokenPipeError, ConnectionResetError, OSError) as error:
                    owner.fail(f"client disconnected from SSE request {request_id}: {error}")

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.httpd.daemon_threads = True
        self.thread = threading.Thread(target=self.httpd.serve_forever, name="process-local-model", daemon=True)

    def frame(self, request_id: int, delta: dict[str, str], finish: str | None) -> bytes:
        payload = {
            "id": f"process-fixture-{request_id}",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "process-fixture-model",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        }
        return ("data: " + json.dumps(payload, separators=(",", ":")) + "\n\n").encode("utf-8")

    @staticmethod
    def first_answer() -> str:
        rows = [
            f"FIRST-ROW-{index:02d} alpha beta gamma delta epsilon zeta eta theta iota kappa"
            for index in range(20)
        ]
        rows.insert(0, "REFLOW-CONTROL-START one two three four five six seven eight nine ten")
        rows.append("REFLOW-CONTROL-END omega psi chi phi")
        return "\n".join(rows)

    def fail(self, message: str) -> None:
        with self.lock:
            self.errors.append(message)
            self.flush_requests()

    def flush_requests(self) -> None:
        write_json(self.artifact_dir / "model-requests.json", {
            "requests": self.requests,
            "completed": sorted(self.completed),
            "errors": list(self.errors),
        })

    def start(self) -> int:
        self.thread.start()
        return int(self.httpd.server_address[1])

    def close(self) -> None:
        self.release_second.set()
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=2)


class ProcessRun:
    def __init__(self, artifacts: pathlib.Path, server_bin: pathlib.Path,
                 wezterm_bin: pathlib.Path, pluto_bin: pathlib.Path, timeout: float,
                 geometry: tuple[int, int] = (40, 10)):
        self.artifacts = artifacts
        self.server_bin = server_bin
        self.wezterm_bin = wezterm_bin
        self.pluto_bin = pluto_bin
        self.timeout = timeout
        self.geometry = geometry
        self.commands: list[dict[str, object]] = []
        self.cleanup: list[dict[str, object]] = []
        self.server_process: subprocess.Popen[bytes] | None = None
        self.model: LocalModel | None = None
        self.runtime_root: pathlib.Path | None = None
        self.pane_ids: dict[str, object] = {}
        self.env: dict[str, str] = {}
        self.config_path: pathlib.Path | None = None
        self.start_time = 0.0
        self.capture_index = 0
        self.state_root: pathlib.Path | None = None
        self.owns_model = True
        self.closed = False

    def command(self, executable: str | pathlib.Path, args: list[str], label: str,
                *, cwd: pathlib.Path | None = None, timeout: float = 10,
                input_bytes: bytes | None = None) -> subprocess.CompletedProcess[bytes]:
        command = [str(executable), *args]
        result = subprocess.run(command, cwd=cwd or self.runtime_root, env=self.env,
                                input=input_bytes, capture_output=True, timeout=timeout)
        record = command_record(command, result)
        record.update({"label": label, "observed_at_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
                       "observed_monotonic": time.monotonic()})
        self.commands.append(record)
        write_json(self.artifacts / "commands.json", self.commands)
        return result

    def require(self, executable: str | pathlib.Path, args: list[str], label: str,
                *, timeout: float = 10, input_bytes: bytes | None = None) -> subprocess.CompletedProcess[bytes]:
        result = self.command(executable, args, label, timeout=timeout, input_bytes=input_bytes)
        if result.returncode != 0:
            raise ProbeError(f"{label} returned {result.returncode}: {result.stderr.decode(errors='replace')}")
        return result

    def setup(self, *, shared_state_root: pathlib.Path | None = None,
              model_server: Any | None = None, resume_latest: bool = False) -> None:
        self.start_time = time.monotonic()
        RUNTIME_BASE.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.runtime_root = pathlib.Path(tempfile.mkdtemp(prefix="proc-", dir=RUNTIME_BASE))
        os.chmod(self.runtime_root, 0o700)
        root = self.runtime_root
        self.state_root = (shared_state_root or root).resolve()
        self.state_root.mkdir(mode=0o700, parents=True, exist_ok=True)
        for name in ("snapshots", "config"):
            (root / name).mkdir(mode=0o700, parents=True, exist_ok=True)
        for name in ("home", "home/.pluto", "home/.config", "data", "state", "cache", "run",
                     "workspace"):
            (self.state_root / name).mkdir(mode=0o700, parents=True, exist_ok=True)
        supervisor_source = HERE / "process_supervisor.py"
        shutil.copy2(supervisor_source, root / supervisor_source.name)
        config_template = HERE / "process_config.lua"
        self.config_path = root / "config" / "process_config.lua"
        shutil.copy2(config_template, self.config_path)
        self.env = proc_env(root, self.config_path)
        self.env["PLUTO_PROCESS_TARGET_COLS"] = str(self.geometry[0])
        self.env["PLUTO_PROCESS_TARGET_ROWS"] = str(self.geometry[1])
        state_paths = {
            "HOME": self.state_root / "home",
            "XDG_CONFIG_HOME": self.state_root / "home" / ".config",
            "XDG_DATA_HOME": self.state_root / "data",
            "XDG_STATE_HOME": self.state_root / "state",
            "XDG_CACHE_HOME": self.state_root / "cache",
            "XDG_RUNTIME_DIR": self.state_root / "run",
            "PLUTO_PROCESS_WORKSPACE": self.state_root / "workspace",
            "PLUTO_PROCESS_HOME": self.state_root / "home",
            "PLUTO_PROCESS_XDG_CONFIG": self.state_root / "home" / ".config",
            "PLUTO_PROCESS_XDG_DATA": self.state_root / "data",
            "PLUTO_PROCESS_XDG_STATE": self.state_root / "state",
            "PLUTO_PROCESS_XDG_CACHE": self.state_root / "cache",
            "PLUTO_PROCESS_XDG_RUNTIME": self.state_root / "run",
        }
        self.env.update({key: str(value) for key, value in state_paths.items()})
        self.env["PLUTO_PROCESS_RESUME_LATEST"] = "1" if resume_latest else "0"
        if model_server is None:
            self.model = LocalModel(self.artifacts)
            self.owns_model = True
        else:
            self.model = model_server
            self.owns_model = False
        port = self.model.start()
        provider_config = f'''default_model = "process-fixture/model"

[agent]
active = "build"
active_provider = "process-fixture"

[providers.process-fixture]
type = "openai"
base_url = "http://127.0.0.1:{port}/v1/chat/completions"
model = "process-fixture-model"
api_key_env = "PROCESS_FIXTURE_API_KEY"

[models."process-fixture/model"]
provider = "process-fixture"
model = "process-fixture-model"
supports_tools = true

[model_catalog]
auto_refresh = false
metadata_enrichment = false

[tools.web_search]
enabled = false

[ui]
resize_reflow_max_rows = 4000
'''
        config_file = self.state_root / "home" / ".pluto" / "config.toml"
        config_file.write_text(provider_config, encoding="utf-8")
        launch = [str(self.server_bin), "--config-file", str(self.config_path)]
        self.env.update({
            "PLUTO_PROCESS_PLUTO": str(self.pluto_bin),
            "PLUTO_PROCESS_ROOT": str(root),
            "PLUTO_PROCESS_WORKSPACE": str(self.state_root / "workspace"),
            "PLUTO_PROCESS_HOME": str(self.state_root / "home"),
            "PLUTO_PROCESS_XDG_CONFIG": str(self.state_root / "home" / ".config"),
            "PLUTO_PROCESS_XDG_DATA": str(self.state_root / "data"),
            "PLUTO_PROCESS_XDG_STATE": str(self.state_root / "state"),
            "PLUTO_PROCESS_XDG_CACHE": str(self.state_root / "cache"),
            "PLUTO_PROCESS_XDG_RUNTIME": str(self.state_root / "run"),
        })
        write_json(self.artifacts / "run.json", {
            "stage": "startup",
            "started_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
            "platform": platform.platform(),
            "python": sys.version,
            "server_binary": str(self.server_bin),
            "wezterm_binary": str(self.wezterm_bin),
            "pluto_binary": str(self.pluto_bin),
            "runtime_root": str(root),
            "shared_state_root": str(self.state_root),
            "artifact_dir": str(self.artifacts),
            "config_path": str(self.config_path),
            "config_sha256": hashlib.sha256(self.config_path.read_bytes()).hexdigest(),
            "pluto_config_path": str(config_file),
            "pluto_config": provider_config,
            "workspace": str(self.state_root / "workspace"),
            "environment": {key: value for key, value in self.env.items()
                            if key not in {"PROCESS_FIXTURE_API_KEY"}},
            "launch_command": launch,
            "cwd": str(root),
            "model_listener": {"host": "127.0.0.1", "port": port},
            "target_geometry": {"columns": self.geometry[0], "rows": self.geometry[1]},
            "configured_scrollback_capacity": 4000,
            "unicode_cell_widths": CELL_WIDTHS,
            "dynamic_projection_exclusions": ["spinner glyph/animation", "elapsed-time/statusline fields", "window title"],
        })
        write_json(self.artifacts / "config-receipt.json", {
            "wezterm_config": self.config_path.read_text(encoding="utf-8"),
            "pluto_config": provider_config,
            "pluto_config_path": str(config_file),
            "pluto_config_sha256": hashlib.sha256(config_file.read_bytes()).hexdigest(),
        })
        stdout = (self.artifacts / "wezterm-server.stdout").open("wb")
        stderr = (self.artifacts / "wezterm-server.stderr").open("wb")
        self.server_process = subprocess.Popen(launch, cwd=root, env=self.env, stdin=subprocess.DEVNULL,
                                               stdout=stdout, stderr=stderr, start_new_session=True)
        (self.artifacts / "wezterm-server-pid.txt").write_text(f"{self.server_process.pid}\n", encoding="ascii")
        deadline = time.monotonic() + self.timeout
        marker = root / "mux-startup.marker"
        ids_path = root / "pane-ids.json"
        while time.monotonic() < deadline:
            if self.server_process.poll() is not None:
                raise ProbeError(f"mux startup: WezTerm server exited {self.server_process.returncode}")
            if marker.exists() and ids_path.exists():
                self.pane_ids = json.loads(ids_path.read_text(encoding="utf-8"))
                break
            time.sleep(POLL_SECONDS)
        else:
            raise TimeoutError("mux startup: mux-startup pane receipt did not appear")
        write_json(self.artifacts / "pane-ids.json", self.pane_ids)
        (self.artifacts / "mux-startup.marker").write_bytes(marker.read_bytes())
        first_snapshot = root / "snapshots" / "process.json"
        snapshot_deadline = time.monotonic() + self.timeout
        while time.monotonic() < snapshot_deadline and not first_snapshot.exists():
            if self.server_process.poll() is not None:
                raise ProbeError(f"mux startup: WezTerm server exited {self.server_process.returncode}")
            time.sleep(POLL_SECONDS)
        if first_snapshot.exists():
            snapshot, _identity = self.snapshot()
            write_json(self.artifacts / "initial-raw-snapshot.json", snapshot)
        else:
            raise TimeoutError("mux startup: first Lua snapshot was not produced")
        version_records: dict[str, object] = {}
        for label, binary, expected in (
            ("wezterm", self.wezterm_bin, f"wezterm {PINNED_VERSION}"),
            ("server", self.server_bin, f"wezterm-mux-server {PINNED_VERSION}"),
            ("pluto", self.pluto_bin, None),
        ):
            result = self.command(binary, ["--version"], f"version-{label}")
            actual = result.stdout.decode("utf-8", errors="replace").strip()
            version_records[label] = {**self.commands[-1], "version": actual}
            if result.returncode != 0:
                raise ProbeError(f"version command failed for {label}: {actual}")
            if expected is not None and actual != expected:
                raise ProbeError(f"wrong {label} release: expected {expected!r}, got {actual!r}")
            if label == "pluto" and not actual.startswith("pluto "):
                raise ProbeError(f"unexpected Pluto version output: {actual!r}")
        write_json(self.artifacts / "versions.json", version_records)
        panes = self.wez_cli("list", "--format", "json", label="startup-list")
        matching = [pane for pane in json.loads(panes.stdout.decode("utf-8"))
                    if str(pane.get("pane_id")) == str(self.pane_ids["target_pane_id"])]
        if len(matching) != 1:
            raise ProbeError(f"startup list contains {len(matching)} target pane entries")
        size = matching[0].get("size", {})
        if (size.get("cols"), size.get("rows")) != self.geometry:
            raise ProbeError(f"startup target geometry is not {self.geometry}: {size}")
        write_json(self.artifacts / "startup-pane.json", matching[0])
        self.capture_until("startup-composer", lambda rows, _snapshot: any("❯" in row for row in rows),
                           timeout=self.timeout, expected_size=self.geometry)

    def wez_cli(self, *args: str, label: str, input_bytes: bytes | None = None) -> subprocess.CompletedProcess[bytes]:
        if self.config_path is None:
            raise ProbeError("WezTerm command attempted before isolated config exists")
        command_args = ["--config-file", str(self.config_path), "cli", "--prefer-mux", "--no-auto-start", *args]
        return self.require(self.wezterm_bin, command_args, label, input_bytes=input_bytes)

    def listed_target(self, label: str) -> dict[str, object]:
        listed = self.wez_cli("list", "--format", "json", label=label)
        panes = json.loads(listed.stdout.decode("utf-8"))
        matching = [pane for pane in panes if str(pane.get("pane_id")) == str(self.pane_ids["target_pane_id"])]
        if len(matching) != 1:
            raise ProbeError(f"{label}: CLI list returned {len(matching)} target panes")
        return matching[0]

    def snapshot(self) -> tuple[dict[str, object], tuple[int, int, int]]:
        if self.runtime_root is None:
            raise ProbeError("capture attempted without runtime root")
        path = self.runtime_root / "snapshots" / "process.json"
        before = path.stat()
        raw_file = path.read_bytes()
        after = path.stat()
        identity_before = (before.st_ino, before.st_mtime_ns, before.st_size)
        identity_after = (after.st_ino, after.st_mtime_ns, after.st_size)
        if identity_before != identity_after:
            raise SnapshotRace("capture snapshot changed during read")
        snapshot = json.loads(raw_file.decode("utf-8"))
        if str(snapshot.get("pane_id")) != str(self.pane_ids.get("target_pane_id")):
            raise ProbeError("capture pane identity changed")
        self.capture_index += 1
        filename = self.artifacts / f"snapshot-{int(snapshot['generation']):06d}.json"
        filename.write_bytes(raw_file)
        raw = str(snapshot["raw_escapes"]).encode("utf-8")
        (self.artifacts / f"snapshot-{int(snapshot['generation']):06d}.escapes").write_bytes(raw)
        return snapshot, identity_after

    def projection(self, snapshot: dict[str, object], expected_size: tuple[int, int] | None,
                   stage: str) -> tuple[dict[str, object], list[str], list[str]]:
        dimensions, history, screen = run_fidelity.capture_parts(
            snapshot, stage, expected_geometry=expected_size, cell_widths=CELL_WIDTHS,
        )
        width = dimensions["columns"]
        history = run_comparison.padded_rows(history, width, f"{stage} history", CELL_WIDTHS)
        screen = run_comparison.padded_rows(screen, width, f"{stage} screen", CELL_WIDTHS)
        rows = [*history, *screen]
        answer_section = self.answer_section(rows, width)
        interaction_rows = [row for row in rows if any(
            marker in row for marker in (
                "first-process-request", "second-held-request", "third-process-request",
                "SECOND-HELD-PREFIX", "SECOND-HELD-SUFFIX", "THIRD-ANSWER-SENTINEL",
            )
        )]
        composer_rows = [row for row in screen if row.startswith(("╭", "│", "╰"))]
        cursor_visibility = str(snapshot["cursor_visibility"])
        if cursor_visibility not in {"Visible", "Hidden"}:
            raise ProbeError(f"unsupported cursor visibility enum {cursor_visibility!r}")
        neutral = {
            "geometry": {"columns": width, "rows": dimensions["viewport_rows"]},
            "answer_rows": answer_section,
            "interaction_rows": interaction_rows,
            "composer_rows": composer_rows,
            "cursor": {
                "x": int(snapshot["cursor_stable_x"]),
                "y": int(snapshot["cursor_stable_y"]) - dimensions["physical_top"],
                "visible": cursor_visibility == "Visible",
            },
        }
        return neutral, history, screen

    @staticmethod
    def answer_source_lines() -> list[str]:
        return LocalModel.first_answer().splitlines()

    @classmethod
    def expected_answer_rows(cls, width: int) -> list[str]:
        if width not in {32, 40}:
            raise ProbeError(f"no fixed independent answer-wrap control for width {width}")
        return [
            row
            for source in cls.answer_source_lines()
            for row in textwrap.wrap(source, width=width - 1, break_long_words=False,
                                     break_on_hyphens=False)
        ]

    @classmethod
    def answer_section(cls, rows: list[str], width: int) -> list[str]:
        start = next((index for index, row in enumerate(rows)
                      if row.startswith("REFLOW-CONTROL-START")), None)
        if start is None:
            return []
        expected_length = len(cls.expected_answer_rows(width))
        return rows[start:start + expected_length]

    def record_contract(self, stage: str, contract: str, detail: object) -> None:
        failures_path = self.artifacts / "contract-failures.json"
        failures = json.loads(failures_path.read_text(encoding="utf-8")) if failures_path.exists() else []
        failures.append({"stage": stage, "contract": contract, "detail": detail})
        write_json(failures_path, failures)

    def assert_answer_rows(self, rows: list[str], width: int, stage: str) -> None:
        expected = [row.ljust(width) for row in self.expected_answer_rows(width)]
        starts = [index for index, row in enumerate(rows)
                  if row.startswith("REFLOW-CONTROL-START")]
        matches = [index for index in starts
                   if rows[index:index + len(expected)] == expected]
        if len(matches) != 1:
            actual = rows[starts[0]:starts[0] + len(expected)] if starts else []
            first_difference = None
            for index, expected_row in enumerate(expected):
                actual_row = actual[index] if index < len(actual) else None
                if actual_row != expected_row:
                    first_difference = {"offset": index, "expected": expected_row,
                                        "actual": actual_row}
                    break
            self.record_contract(stage, "exact-first-answer-wrap", {
                "width": width,
                "expected_physical_rows": len(expected),
                "matching_sequence_count": len(matches),
                "first_difference": first_difference,
                "actual_section": self.answer_section(rows, width),
                "expected_section": expected,
            })
        marker_text = "\n".join(rows)
        expected_markers = [
            "REFLOW-CONTROL-START",
            *(f"FIRST-ROW-{index:02d}" for index in range(20)),
            "REFLOW-CONTROL-END",
        ]
        marker_counts = {marker: marker_text.count(marker) for marker in expected_markers}
        bad_counts = {marker: count for marker, count in marker_counts.items() if count != 1}
        if bad_counts:
            self.record_contract(stage, "first-answer-marker-multiplicity", {
                "expected_each_once": expected_markers,
                "actual_counts": marker_counts,
                "invalid_counts": bad_counts,
            })

    @staticmethod
    def composer_rows(width: int) -> list[str]:
        content_width = width - 1
        border = "─" * (content_width - 2)
        inner = content_width - 4
        prompt = "❯ "
        content = "│ " + prompt + " " * (inner - 2) + " │"
        return [row.ljust(width) for row in (
            "╭" + border + "╮", content, "╰" + border + "╯",
        )]

    def assert_composer(self, snapshot: dict[str, object], screen: list[str],
                        geometry: tuple[int, int], stage: str) -> None:
        width, height = geometry
        expected = self.composer_rows(width)
        starts = [index for index, row in enumerate(screen) if row == expected[0]]
        valid = [index for index in starts if screen[index:index + 3] == expected]
        if len(valid) != 1:
            self.record_contract(stage, "composer-border-and-empty-input", {
                "width": width, "expected_rows": expected,
                "matching_block_count": len(valid), "screen_rows": screen,
            })
            return
        input_y = valid[0] + 1
        cursor = {
            "x": int(snapshot["cursor_stable_x"]),
            "y": int(snapshot["cursor_stable_y"]) - int(snapshot["physical_top"]),
            "visible": snapshot["cursor_visibility"] == "Visible",
        }
        expected_cursor = {"x": 4, "y": input_y, "visible": True}
        if cursor != expected_cursor or input_y >= height:
            self.record_contract(stage, "visible-caret-on-empty-composer", {
                "expected": expected_cursor, "actual": cursor, "viewport_height": height,
            })
        self.crosscheck_cli_cursor(snapshot, geometry, stage)

    def crosscheck_cli_cursor(self, snapshot: dict[str, object], geometry: tuple[int, int], stage: str) -> None:
        pane = self.listed_target(stage + "-cli-crosscheck")
        size = pane.get("size", {})
        observed_geometry = (size.get("cols"), size.get("rows"))
        lua_geometry = (int(snapshot["columns"]), int(snapshot["viewport_rows"]))
        cli_cursor = {"x": pane.get("cursor_x"), "y": pane.get("cursor_y"),
                      "visibility": pane.get("cursor_visibility")}
        lua_cursor = {"x": int(snapshot["cursor_stable_x"]),
                      "y": int(snapshot["cursor_stable_y"]) - int(snapshot["physical_top"]),
                      "visibility": snapshot["cursor_visibility"]}
        if observed_geometry != geometry or lua_geometry != geometry or cli_cursor != lua_cursor:
            self.record_contract(stage, "independent-cli-lua-geometry-cursor-agreement", {
                "expected_geometry": geometry, "cli_geometry": observed_geometry,
                "lua_geometry": lua_geometry, "cli_cursor": cli_cursor, "lua_cursor": lua_cursor,
            })

    def assert_busy(self, snapshot: dict[str, object], screen: list[str],
                    geometry: tuple[int, int], stage: str) -> None:
        rows = [row.rstrip(" ") for row in screen]
        busy = [row for row in rows if any(marker in row for marker in ACTIVITY_MARKERS)]
        if len(busy) != 1:
            self.record_contract(stage, "visible-busy-state", {"busy_rows": busy, "screen_rows": rows})
        self.assert_composer(snapshot, screen, geometry, stage)

    def assert_idle(self, snapshot: dict[str, object], screen: list[str],
                    geometry: tuple[int, int], stage: str) -> None:
        rows = [row.rstrip(" ") for row in screen]
        busy = [row for row in rows if any(marker in row for marker in ACTIVITY_MARKERS)]
        if busy:
            self.record_contract(stage, "idle-after-stream", {"busy_rows": busy})
        self.assert_composer(snapshot, screen, geometry, stage)

    def assert_marker_once(self, rows: list[str], marker: str, stage: str) -> None:
        text = "\n".join(rows)
        count = text.count(marker)
        if count != 1:
            self.record_contract(stage, "marker-multiplicity", {"marker": marker, "count": count})

    def assert_no_composer_in_history(self, history: list[str], stage: str) -> None:
        forbidden = [row for row in history if any(
            marker in row for marker in ("╭", "╰", *ACTIVITY_MARKERS)
        )]
        if forbidden:
            self.record_contract(stage, "no-composer-or-writing-status-in-native-history", {
                "rows": forbidden,
            })

    def capture_until(self, stage: str, predicate, *, timeout: float,
                      expected_size: tuple[int, int] | None = None,
                      stable_count: int = 3) -> tuple[dict[str, object], list[str], list[str]]:
        deadline = time.monotonic() + timeout
        last_generation = -1
        prior_projection: dict[str, object] | None = None
        stable: list[dict[str, object]] = []
        last_error: Exception | None = None
        while time.monotonic() < deadline:
            try:
                snapshot, identity = self.snapshot()
            except (FileNotFoundError, SnapshotRace) as error:
                last_error = error
                time.sleep(POLL_SECONDS)
                continue
            generation = int(snapshot["generation"])
            if generation <= last_generation:
                time.sleep(POLL_SECONDS)
                continue
            last_generation = generation
            observed_size = (int(snapshot["columns"]), int(snapshot["viewport_rows"]))
            if expected_size is not None and observed_size != expected_size:
                stable.clear()
                prior_projection = None
                last_error = ProbeError(
                    f"waiting for geometry {expected_size}; latest generation has {observed_size}"
                )
                time.sleep(POLL_SECONDS)
                continue
            projection, history, screen = self.projection(snapshot, expected_size, stage)
            if not predicate([*history, *screen], snapshot):
                stable.clear()
                prior_projection = None
                time.sleep(POLL_SECONDS)
                continue
            if projection == prior_projection:
                stable.append({"snapshot": snapshot, "projection": projection,
                               "identity": identity, "history": history, "screen": screen})
            else:
                prior_projection = projection
                stable = [{"snapshot": snapshot, "projection": projection,
                           "identity": identity, "history": history, "screen": screen}]
            if len(stable) >= stable_count:
                selected = stable[-1]
                event = {
                    "stage": stage,
                    "capture_generations": [int(item["snapshot"]["generation"]) for item in stable[-stable_count:]],
                    "file_identities": [list(item["identity"]) for item in stable[-stable_count:]],
                    "projection": selected["projection"],
                    "dimensions": {
                        key: selected["snapshot"][key] for key in (
                            "columns", "viewport_rows", "scrollback_rows", "physical_top",
                            "scrollback_top", "capture_top", "cursor_stable_x", "cursor_stable_y",
                            "cursor_visibility", "cursor_shape",
                        )
                    },
                    "raw_capture_sha256": hashlib.sha256(
                        str(selected["snapshot"]["raw_escapes"]).encode("utf-8")
                    ).hexdigest(),
                }
                checkpoints_path = self.artifacts / "checkpoints.json"
                checkpoints = json.loads(checkpoints_path.read_text(encoding="utf-8")) if checkpoints_path.exists() else []
                checkpoints.append(event)
                write_json(checkpoints_path, checkpoints)
                self.crosscheck_cli_cursor(selected["snapshot"], (
                    int(selected["snapshot"]["columns"]),
                    int(selected["snapshot"]["viewport_rows"]),
                ), stage)
                return selected["snapshot"], selected["history"], selected["screen"]
            time.sleep(POLL_SECONDS)
        suffix = f"; last capture error: {last_error}" if last_error else ""
        raise TimeoutError(f"capture {stage!r} did not reach three stable generations{suffix}")

    def send_keys(self, text: str, stage: str) -> None:
        pane_id = str(self.pane_ids["target_pane_id"])
        self.wez_cli("send-text", "--no-paste", "--pane-id", pane_id,
                     label=stage, input_bytes=text.encode("utf-8"))

    def expect_request(self, count: int, timeout: float) -> dict[str, object]:
        deadline = time.monotonic() + timeout
        assert self.model is not None
        while time.monotonic() < deadline:
            with self.model.lock:
                requests = list(self.model.requests)
                completed = set(self.model.completed)
                errors = list(self.model.errors)
            if errors:
                raise ProbeError(f"local model transport: {errors}")
            if len(requests) >= count:
                request = requests[count - 1]
                if not request["authorization_matches_synthetic"]:
                    raise ProbeError(f"request {count} did not carry the private synthetic credential")
                return {**request, "completed": count in completed}
            time.sleep(POLL_SECONDS)
        raise TimeoutError(f"transport: request {count} was not received before the deadline")

    def assert_request_contract(self, request: dict[str, object], index: int,
                                prompts: list[str]) -> None:
        expected_users = prompts[:index]
        expected_roles = ["system"]
        for _turn in range(index - 1):
            expected_roles.extend(("user", "assistant"))
        expected_roles.append("user")
        violations = {
            key: {"expected": expected, "actual": request.get(key)}
            for key, expected in (
                ("index", index),
                ("method", "POST"),
                ("path", "/v1/chat/completions"),
                ("model", "process-fixture-model"),
                ("stream", True),
                ("user_messages", expected_users),
                ("message_roles", expected_roles),
                ("authorization_present", True),
                ("authorization_matches_synthetic", True),
            )
            if request.get(key) != expected
        }
        if violations:
            self.record_contract(f"request-{index}", "exact-local-model-request-contract", violations)

    def resize_action(self, direction: str, amount: int, stage: str,
                      target: tuple[int, int]) -> None:
        observed = time.monotonic()
        self.wez_cli("adjust-pane-size", "--pane-id", str(self.pane_ids["target_pane_id"]),
                     "--amount", str(amount), direction, label=stage)
        finished = time.monotonic()
        pane = self.listed_target(stage + "-geometry")
        size = pane.get("size", {})
        actual = (size.get("cols"), size.get("rows"))
        record = {"direction": direction, "amount": amount,
                  "command_finished_monotonic": finished,
                  "command_started_monotonic": observed,
                  "geometry_observed_monotonic": time.monotonic(),
                  "target_geometry": list(target),
                  "observed_geometry": list(actual)}
        path = self.artifacts / "resize-actions.json"
        prior = json.loads(path.read_text(encoding="utf-8")) if path.exists() else []
        prior.append(record)
        write_json(path, prior)
        if actual != target:
            raise ProbeError(f"resize {stage}: CLI geometry {actual} does not match {target}")

    def resize(self, direction: str, amount: int, stage: str,
               target: tuple[int, int]) -> dict[str, object]:
        self.resize_action(direction, amount, stage, target)
        snapshot, _, _ = self.capture_until(stage, lambda _rows, _snapshot: True,
                                           timeout=self.timeout, expected_size=target)
        return snapshot

    def run_lifecycle(self) -> dict[str, object]:
        # Actual PTY key routing: send-text --no-paste writes characters plus CR to Pluto.
        prompts = [
            "first-process-request",
            "second-held-request",
            "third-process-request",
        ]
        self.send_keys(prompts[0] + "\r", "keyboard-submit-first")
        request1 = self.expect_request(1, self.timeout)
        if request1["path"] != "/v1/chat/completions" or request1["model"] != "process-fixture-model" or request1["stream"] is not True:
            raise ProbeError(f"transport: first request fields differ from fixture: {request1}")
        if not self.wait_completed(1, self.timeout):
            raise TimeoutError("transport: first response did not finish")
        snapshot1, history1, screen1 = self.capture_until(
            "first-answer-idle", lambda _rows, _snapshot: True,
            timeout=self.timeout, expected_size=(40, 10),
        )
        self.assert_answer_rows([*history1, *screen1], 40, "first-answer-idle")
        self.assert_idle(snapshot1, screen1, (40, 10), "first-answer-idle")
        self.assert_no_composer_in_history(history1, "first-answer-idle")
        self.write_observation("first-answer-idle", snapshot1, history1, screen1, {
            "request_index": 1, "request_completed": True,
            "first_answer_rows": self.expected_answer_rows(40),
            "response_marker_order": self.marker_order([*history1, *screen1]),
        })

        self.send_keys(prompts[1] + "\r", "keyboard-submit-second")
        request2 = self.expect_request(2, self.timeout)
        self.assert_request_contract(request2, 2, prompts)
        if not self.model or not self.model.second_started.wait(self.timeout):
            raise TimeoutError("transport: second response did not reach its held prefix")
        if self.model.release_second.is_set() or request2["completed"]:
            raise ProbeError("transport: the second model stream was not held open")
        snapshot2, history2, screen2 = self.capture_until(
            "second-stream-held-40", lambda _rows, _snapshot: True,
            timeout=self.timeout, expected_size=(40, 10),
        )
        self.assert_answer_rows([*history2, *screen2], 40, "second-stream-held-40")
        self.assert_busy(snapshot2, screen2, (40, 10), "second-stream-held-40")
        self.assert_marker_once([*history2, *screen2], "SECOND-HELD-PREFIX", "second-stream-held-40")
        self.write_observation("second-stream-held-40", snapshot2, history2, screen2, {
            "request_index": 2, "http_stream_open": True,
            "first_answer_rows": self.expected_answer_rows(40),
        })

        self.resize("Left", 8, "held-stream-width-32", (32, 10))
        snapshot32, history32, screen32 = self.capture_until(
            "second-stream-held-reflow-32", lambda _rows, _snapshot: True,
            timeout=self.timeout, expected_size=(32, 10),
        )
        self.assert_answer_rows([*history32, *screen32], 32, "second-stream-held-reflow-32")
        self.assert_busy(snapshot32, screen32, (32, 10), "second-stream-held-reflow-32")
        self.assert_no_composer_in_history(history32, "second-stream-held-reflow-32")
        self.assert_marker_once([*history32, *screen32], "SECOND-HELD-PREFIX", "second-stream-held-reflow-32")
        self.write_observation("second-stream-held-reflow-32", snapshot32, history32, screen32, {
            "request_index": 2, "http_stream_open": True,
            "first_answer_rows": self.expected_answer_rows(32),
            "resize_deadline_observed": True,
        })

        # Issue a tight width cycle without waiting for renderer quiet periods between commands.
        for index, (direction, target_width) in enumerate((
            ("Right", 40), ("Left", 32), ("Right", 40), ("Left", 32), ("Right", 40),
        ), start=1):
            self.resize_action(direction, 8, f"held-stream-rapid-{index}", (target_width, 10))
        snapshot40, history40, screen40 = self.capture_until(
            "second-stream-held-rapid-cycle-settled", lambda _rows, _snapshot: True,
            timeout=self.timeout, expected_size=(40, 10),
        )
        self.assert_answer_rows([*history40, *screen40], 40, "second-stream-held-rapid-cycle-settled")
        self.assert_busy(snapshot40, screen40, (40, 10), "second-stream-held-rapid-cycle-settled")
        self.assert_no_composer_in_history(history40, "second-stream-held-rapid-cycle-settled")
        if self.model.release_second.is_set():
            raise ProbeError("second model stream released during the resize cycle")

        self.model.release_second.set()
        if not self.wait_completed(2, self.timeout):
            raise TimeoutError("transport: second response did not finish after explicit release")
        snapshot_after, history_after, screen_after = self.capture_until(
            "second-answer-idle-40", lambda _rows, _snapshot: True,
            timeout=self.timeout, expected_size=(40, 10),
        )
        self.assert_answer_rows([*history_after, *screen_after], 40, "second-answer-idle-40")
        self.assert_idle(snapshot_after, screen_after, (40, 10), "second-answer-idle-40")
        self.assert_marker_once([*history_after, *screen_after], "SECOND-HELD-PREFIX", "second-answer-idle-40")
        self.assert_marker_once([*history_after, *screen_after], "SECOND-HELD-SUFFIX", "second-answer-idle-40")
        self.write_observation("second-answer-idle-40", snapshot_after, history_after, screen_after, {
            "request_index": 2, "request_completed": True,
        })

        self.send_keys(prompts[2] + "\r", "keyboard-submit-third")
        request3 = self.expect_request(3, self.timeout)
        self.assert_request_contract(request3, 3, prompts)
        if not self.wait_completed(3, self.timeout):
            raise TimeoutError("transport: third response did not finish")
        snapshot3, history3, screen3 = self.capture_until(
            "third-answer-idle-40", lambda _rows, _snapshot: True,
            timeout=self.timeout, expected_size=(40, 10),
        )
        self.assert_answer_rows([*history3, *screen3], 40, "third-answer-idle-40")
        self.assert_idle(snapshot3, screen3, (40, 10), "third-answer-idle-40")
        for marker in ("SECOND-HELD-PREFIX", "SECOND-HELD-SUFFIX", "THIRD-ANSWER-SENTINEL"):
            self.assert_marker_once([*history3, *screen3], marker, "third-answer-idle-40")
        with self.model.lock:
            if len(self.model.requests) != 3 or sorted(self.model.completed) != [1, 2, 3]:
                raise ProbeError(f"transport: expected exactly three completed requests: {self.model.requests!r}")
            request_chain = [item.get("user_messages", []) for item in self.model.requests]
        if request_chain != [prompts[:1], prompts[:2], prompts[:3]]:
            self.record_contract("third-answer-idle-40", "exact-model-user-message-sequence", {
                "expected": [prompts[:1], prompts[:2], prompts[:3]], "actual": request_chain,
            })
        self.write_observation("third-answer-idle-40", snapshot3, history3, screen3, {
            "request_index": 3, "request_completed": True,
            "request_user_messages": request_chain,
        })

        self.send_keys("\x03\x03", "keyboard-clean-exit")
        status_path = self.runtime_root / "process-status.json"
        deadline = time.monotonic() + self.timeout
        while time.monotonic() < deadline and not status_path.exists():
            time.sleep(POLL_SECONDS)
        if not status_path.exists():
            raise TimeoutError("process exit: Pluto did not exit after its actual Ctrl-C confirmation gesture")
        process_status = json.loads(status_path.read_text(encoding="utf-8"))
        if process_status.get("returncode") != 0:
            raise ProbeError(f"process exit: Pluto returned {process_status.get('returncode')}")
        self.capture_until("clean-process-exit", lambda _rows, _snapshot: True,
                           timeout=min(self.timeout, 5), expected_size=(40, 10))
        db_receipt = self.verify_persisted(prompts)
        release = self.runtime_root / "exit-release"
        release.write_text("release supervisor\n", encoding="ascii")
        pane_pid = self.runtime_root / "pluto.pid"
        pid = int(pane_pid.read_text(encoding="ascii").strip()) if pane_pid.exists() else None
        if pid is None:
            raise ProbeError("process exit receipt omitted Pluto PID")
        if self.process_alive(pid):
            raise ProbeError(f"process exit: Pluto PID {pid} remains alive after status receipt")
        supervisor_deadline = time.monotonic() + self.timeout
        while time.monotonic() < supervisor_deadline:
            listed = self.wez_cli("list", "--format", "json", label="process-exit-pane-observation")
            panes = json.loads(listed.stdout.decode("utf-8"))
            if all(str(pane.get("pane_id")) != str(self.pane_ids["target_pane_id"]) for pane in panes):
                break
            time.sleep(POLL_SECONDS)
        else:
            raise TimeoutError("process exit: owned Pluto pane remained after the supervisor release")
        contract_path = self.artifacts / "contract-failures.json"
        contract_failures = json.loads(contract_path.read_text(encoding="utf-8")) if contract_path.exists() else []
        return {
            "status": "passed" if not contract_failures else "contract-failed",
            "contract_failures": contract_failures,
            "requests": 3,
            "process_returncode": process_status["returncode"],
            "pluto_pid": pid,
            "database": db_receipt,
            "resize_action_count": len(json.loads((self.artifacts / "resize-actions.json").read_text())),
            "width32_projection": next(item["projection"] for item in json.loads((self.artifacts / "checkpoints.json").read_text()) if item["stage"] == "second-stream-held-reflow-32"),
        }

    def wait_completed(self, index: int, timeout: float) -> bool:
        if self.model is None:
            return False
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            with self.model.lock:
                errors = list(self.model.errors)
                complete = index in self.model.completed
            if errors:
                raise ProbeError(f"local model transport: {errors}")
            if complete:
                return True
            time.sleep(POLL_SECONDS)
        return False

    @staticmethod
    def marker_order(rows: list[str]) -> list[str]:
        text = "\n".join(rows)
        pattern = re.compile(
            r"REFLOW-CONTROL-(?:START|END)|FIRST-ROW-\d{2}|"
            r"SECOND-HELD-(?:PREFIX|SUFFIX)|THIRD-ANSWER-SENTINEL"
        )
        return [match.group(0) for match in pattern.finditer(text)]

    def write_observation(self, stage: str, snapshot: dict[str, object], history: list[str],
                          screen: list[str], details: dict[str, object]) -> None:
        width = int(snapshot["columns"])
        observation = {
            "stage": stage,
            "geometry": {"columns": width, "rows": int(snapshot["viewport_rows"])},
            "history_row_count": int(snapshot["physical_top"]) - int(snapshot["scrollback_top"]),
            "history_rows": history,
            "screen_rows": screen,
            "cursor": {
                "x": int(snapshot["cursor_stable_x"]),
                "y": int(snapshot["cursor_stable_y"]) - int(snapshot["physical_top"]),
                "visible": snapshot["cursor_visibility"] == "Visible",
            },
            "vendor_dimensions": {key: snapshot[key] for key in (
                "scrollback_rows", "physical_top", "scrollback_top", "capture_top",
            )},
            "vendor_cursor": {key: snapshot[key] for key in (
                "cursor_stable_x", "cursor_stable_y", "cursor_shape", "cursor_visibility",
            )},
            "capture_generation": snapshot["generation"],
            "raw_sha256": hashlib.sha256(str(snapshot["raw_escapes"]).encode("utf-8")).hexdigest(),
            "details": details,
        }
        path = self.artifacts / "observations.json"
        prior = json.loads(path.read_text(encoding="utf-8")) if path.exists() else []
        prior.append(observation)
        write_json(path, prior)

    def verify_persisted(self, prompts: list[str]) -> dict[str, object]:
        if self.runtime_root is None:
            raise ProbeError("persistence check has no isolated runtime root")
        state_root = self.state_root or self.runtime_root
        if state_root is None:
            raise ProbeError("persistence check has no isolated runtime or state root")
        database = state_root / "home" / ".pluto" / "pluto.db"
        if not database.is_file():
            raise ProbeError(f"persistence: isolated session database is missing: {database}")
        connection = sqlite3.connect(f"file:{database}?mode=ro", uri=True, timeout=3)
        try:
            rows = connection.execute(
                "SELECT role, content, entry_kind FROM messages ORDER BY rowid"
            ).fetchall()
        finally:
            connection.close()
        actual_rows = [(str(role), str(content), str(kind)) for role, content, kind in rows]
        expected_assistants = [
            LocalModel.first_answer(),
            "SECOND-HELD-PREFIX stream remains open SECOND-HELD-SUFFIX",
            "THIRD-ANSWER-SENTINEL",
        ]
        expected_messages = [
            pair
            for prompt, answer in zip(prompts, expected_assistants, strict=True)
            for pair in (("user", prompt, "message"), ("assistant", answer, "message"))
        ]
        unexpected_roles = [row for row in actual_rows if row[0] not in {"user", "assistant"}]
        if actual_rows != expected_messages or unexpected_roles:
            self.record_contract("persistence", "exact-persisted-user-assistant-sequence", {
                "expected": expected_messages,
                "actual_rows": actual_rows,
                "unexpected_roles": unexpected_roles,
                "all_database_rows": rows,
            })
        users = [content for role, content, _kind in actual_rows if role == "user"]
        assistants = [content for role, content, _kind in actual_rows if role == "assistant"]
        receipt = {"database_path": str(database), "rows": rows, "user_messages": users,
                   "assistant_messages": assistants,
                   "expected_messages": expected_messages,
                   "message_sequence_matches": actual_rows == expected_messages,
                   "database_sha256": hashlib.sha256(database.read_bytes()).hexdigest()}
        write_json(self.artifacts / "persistence.json", receipt)
        return receipt

    @staticmethod
    def process_alive(pid: int) -> bool:
        try:
            os.kill(pid, 0)
            return True
        except ProcessLookupError:
            return False
        except PermissionError:
            return True

    def close(self) -> None:
        if self.closed:
            return
        if self.model is not None and self.owns_model:
            try:
                self.model.close()
                self.cleanup.append({"operation": "model-server-shutdown", "ok": True})
            except Exception as error:
                self.cleanup.append({"operation": "model-server-shutdown", "error": f"{type(error).__name__}: {error}"})
        elif self.model is not None:
            self.cleanup.append({"operation": "shared-model-server-retained", "ok": True})
        if self.runtime_root is not None:
            pid_path = self.runtime_root / "pluto.pid"
            status_path = self.runtime_root / "process-status.json"
            if pid_path.exists():
                pid = int(pid_path.read_text(encoding="ascii").strip())
                if self.process_alive(pid):
                    try:
                        os.kill(pid, signal.SIGTERM)
                        self.cleanup.append({"operation": "terminate-owned-pluto", "pid": pid,
                                             "signal": "SIGTERM"})
                    except ProcessLookupError:
                        self.cleanup.append({"operation": "terminate-owned-pluto", "pid": pid,
                                             "already_exited": True})
                    deadline = time.monotonic() + 3
                    while time.monotonic() < deadline and self.process_alive(pid):
                        time.sleep(POLL_SECONDS)
                    if self.process_alive(pid):
                        try:
                            os.kill(pid, signal.SIGKILL)
                            self.cleanup.append({"operation": "kill-owned-pluto", "pid": pid,
                                                 "signal": "SIGKILL"})
                        except ProcessLookupError:
                            self.cleanup.append({"operation": "kill-owned-pluto", "pid": pid,
                                                 "already_exited": True})
                    deadline = time.monotonic() + 3
                    while time.monotonic() < deadline and self.process_alive(pid):
                        time.sleep(POLL_SECONDS)
                dead = not self.process_alive(pid)
                self.cleanup.append({"operation": "verify-owned-pluto-exit", "pid": pid,
                                     "status_receipt_present": status_path.exists(), "dead": dead})
                if not dead:
                    self.cleanup[-1]["error"] = "owned Pluto process remains alive after cleanup"
        if self.config_path is not None and self.pane_ids:
            owned = {str(value) for key, value in self.pane_ids.items()
                     if key.endswith("_pane_id") and value is not None}
            try:
                listed = self.command(self.wezterm_bin,
                    ["--config-file", str(self.config_path), "cli", "--prefer-mux", "--no-auto-start",
                     "list", "--format", "json"], "cleanup-list-owned-panes", timeout=4)
                if listed.returncode != 0:
                    raise ProbeError(f"cleanup list owned panes returned {listed.returncode}: "
                                     f"{listed.stderr.decode(errors='replace')}")
                present = {str(pane.get("pane_id")) for pane in
                           json.loads(listed.stdout.decode("utf-8"))}
                for pane_id in sorted(owned):
                    if pane_id not in present:
                        self.cleanup.append({"operation": "wezterm-owned-pane-already-absent",
                                             "pane_id": pane_id, "ok": True})
                        continue
                    result = self.command(self.wezterm_bin,
                        ["--config-file", str(self.config_path), "cli", "--prefer-mux", "--no-auto-start",
                         "kill-pane", "--pane-id", pane_id], f"cleanup-kill-pane-{pane_id}", timeout=4)
                    self.cleanup.append({"operation": "wezterm-kill-owned-pane", "pane_id": pane_id,
                                         "returncode": result.returncode,
                                         "stderr": result.stderr.decode(errors="replace")})
            except Exception as error:
                self.cleanup.append({"operation": "wezterm-list-owned-panes",
                                     "error": f"{type(error).__name__}: {error}"})
        if self.server_process is not None:
            if self.server_process.poll() is None:
                self.server_process.terminate()
                try:
                    self.server_process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    self.server_process.kill()
                    self.server_process.wait(timeout=5)
            self.cleanup.append({"operation": "wezterm-server-exit", "pid": self.server_process.pid,
                                 "returncode": self.server_process.returncode})
        if self.runtime_root is not None:
            for relative, destination in (
                ("pluto-launch.stderr", "pluto-launch.stderr"),
                ("pluto.pid", "pluto.pid"),
                ("process-status.json", "process-status.json"),
                ("snapshots/process.json", "last-runtime-snapshot.json"),
            ):
                source = self.runtime_root / relative
                if source.is_file():
                    try:
                        shutil.copy2(source, self.artifacts / destination)
                        self.cleanup.append({"operation": "retain-runtime-diagnostic", "source": relative,
                                             "destination": destination, "ok": True})
                    except OSError as error:
                        self.cleanup.append({"operation": "retain-runtime-diagnostic", "source": relative,
                                             "error": str(error)})
            try:
                shutil.rmtree(self.runtime_root)
                self.cleanup.append({"operation": "remove-runtime-root", "ok": True})
            except OSError as error:
                self.cleanup.append({"operation": "remove-runtime-root", "error": str(error)})
        write_json(self.artifacts / "cleanup.json", self.cleanup)
        self.closed = True


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", required=True)
    parser.add_argument("--server", required=True, type=pathlib.Path)
    parser.add_argument("--wezterm", required=True, type=pathlib.Path)
    parser.add_argument("--pluto", required=True, type=pathlib.Path)
    parser.add_argument("--artifacts", type=pathlib.Path, default=DEFAULT_ARTIFACTS)
    parser.add_argument("--timeout-seconds", type=float, default=DEFAULT_TIMEOUT)
    args = parser.parse_args(argv)
    if not 0 < args.timeout_seconds <= 300:
        parser.error("--timeout-seconds must be between 0 and 300")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    binaries = {}
    for label, path in (("server", args.server), ("wezterm", args.wezterm), ("pluto", args.pluto)):
        try:
            binaries[label] = path.resolve(strict=True)
        except OSError as error:
            print(f"{label} binary is unavailable: {path}: {error}", file=sys.stderr)
            return 2
    run_id = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ") + f"-{os.getpid()}-{uuid.uuid4().hex[:8]}"
    artifact_dir = args.artifacts.resolve() / run_id
    artifact_dir.mkdir(mode=0o700, parents=True)
    probe = ProcessRun(artifact_dir, binaries["server"], binaries["wezterm"], binaries["pluto"], args.timeout_seconds)
    result: dict[str, object] = {"run_id": run_id, "status": "failed", "artifact_dir": str(artifact_dir)}
    try:
        probe.setup()
        result.update(probe.run_lifecycle())
    except Exception as error:
        result["failure"] = {"kind": type(error).__name__, "message": str(error)}
        print(f"process gate failed: {type(error).__name__}: {error}", file=sys.stderr)
    finally:
        probe.close()
        cleanup_failures = [item for item in probe.cleanup if "error" in item or
                            (item.get("operation") == "wezterm-kill-owned-pane" and item.get("returncode") != 0)]
        if cleanup_failures:
            result["cleanup_failures"] = cleanup_failures
            result["status"] = "failed"
        write_json(artifact_dir / "result.json", result)
        write_json(artifact_dir / "commands.json", probe.commands)
        print(f"process gate artifacts: {artifact_dir}")
    return 0 if result.get("status") == "passed" else 1


if __name__ == "__main__":
    raise SystemExit(main())
