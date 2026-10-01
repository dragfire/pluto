#!/usr/bin/env python3
"""Replay FrameDriver byte checkpoints through persistent tmux and WezTerm panes."""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import os
import pathlib
import platform
import re
import shlex
import shutil
import subprocess
import tempfile
import time
import uuid

import run_comparison as comparison
import run_fidelity
import application_expectations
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
ARTIFACTS = HERE / "artifacts" / "driver-sequences"
ENCODER_MANIFEST = HERE / "encoder" / "Cargo.toml"
CONFIG_TEMPLATE = HERE / "comparison_config.lua"
RESIZE_CONFIG_TEMPLATE = HERE / "driver_resize_config.lua"
RUNTIME_BASE = pathlib.Path("/private/tmp/wezterm-headless-run")
EXPECTED_CASES = [
    "batch-append", "reconstruction", "live-growth", "overlay-covers-shell",
    "overlay-append-lifts-shell", "overlay-close-evicts-shell", "two-row-pane",
    "one-row-pane", "cursor-in-place-update", "replay-complete-append",
    "replay-bounded-append", "resize-width-cycle", "resize-height-only-cycle",
]
ACTION_KINDS = {"seed", "update", "replay-complete", "replay-bounded", "native-resize"}
SHELL_LOCATIONS = {"absent", "screen", "history", "either"}
EXPECTED_GEOMETRIES = {
    "batch-append": (8, 4),
    "reconstruction": (8, 4),
    "live-growth": (8, 4),
    "overlay-covers-shell": (8, 4),
    "overlay-append-lifts-shell": (8, 4),
    "overlay-close-evicts-shell": (8, 4),
    "two-row-pane": (8, 2),
    "one-row-pane": (8, 1),
    "cursor-in-place-update": (8, 4),
    "replay-complete-append": (8, 4),
    "replay-bounded-append": (8, 4),
    "resize-width-cycle": (40, 10),
    "resize-height-only-cycle": (40, 10),
}
RESIZE_CASES = {"resize-width-cycle", "resize-height-only-cycle"}


def parse_export(raw: bytes) -> list[dict[str, object]]:
    records: list[dict[str, object]] = []
    current: dict[str, object] | None = None
    for line in raw.decode("ascii").splitlines():
        fields = line.split("\t")
        if fields[0] == "CASE" and len(fields) == 6:
            if fields[5] not in {"true", "false"}:
                raise ProbeError(f"case {fields[1]!r} has invalid resize-envelope boolean {fields[5]!r}")
            if fields[1] not in EXPECTED_CASES:
                raise ProbeError(f"driver exporter returned unknown case {fields[1]!r}")
            current = {
                "name": fields[1],
                "width": int(fields[2]),
                "height": int(fields[3]),
                "floor": int(fields[4]),
                "resize_envelope": fields[5] == "true",
                "steps": [],
            }
            if any(case["name"] == fields[1] for case in records):
                raise ProbeError(f"driver exporter repeated case {fields[1]!r}")
            records.append(current)
        elif fields[0] == "STEP" and len(fields) == 19 and current is not None:
            name = str(current["name"])
            if fields[1] != name:
                raise ProbeError(f"step case {fields[1]!r} differs from current case {name!r}")
            hex_bytes = fields[18]
            if len(hex_bytes) % 2:
                raise ProbeError(f"step {fields[3]} has odd-length byte hex")
            resize_width = None if fields[16] == "-" else int(fields[16])
            resize_height = None if fields[17] == "-" else int(fields[17])
            if (resize_width is None) != (resize_height is None):
                raise ProbeError(f"step {fields[3]} has an incomplete native resize target")
            kind = fields[4]
            if kind not in ACTION_KINDS:
                raise ProbeError(f"step {fields[3]} has unknown action kind {kind!r}")
            shell_location = fields[14]
            if shell_location not in SHELL_LOCATIONS:
                raise ProbeError(f"step {fields[3]} has unknown shell location {shell_location!r}")
            cursor_mode = fields[10]
            if cursor_mode not in {"none", "absolute", "anchor"}:
                raise ProbeError(f"step {fields[3]} has unknown cursor mode {cursor_mode!r}")
            cursor_fields = fields[11:14]
            if cursor_mode == "none" and cursor_fields != ["-", "-", "-"]:
                raise ProbeError(f"step {fields[3]} supplies coordinates for a disabled cursor contract")
            if cursor_mode == "absolute" and (cursor_fields[0] == "-" or cursor_fields[1] == "-" or cursor_fields[2] != "-"):
                raise ProbeError(f"step {fields[3]} has an invalid absolute cursor contract")
            if cursor_mode == "anchor" and (cursor_fields[0] == "-" or cursor_fields[1] == "-" or cursor_fields[2] == "-"):
                raise ProbeError(f"step {fields[3]} has an incomplete anchored cursor contract")
            if (kind == "native-resize") != (resize_width is not None):
                raise ProbeError(f"step {fields[3]} resize metadata disagrees with action kind")
            if kind == "native-resize" and (resize_width, resize_height) != (int(fields[6]), int(fields[7])):
                raise ProbeError(f"step {fields[3]} resize target disagrees with its capture geometry")
            if kind == "native-resize" and hex_bytes:
                raise ProbeError(f"step {fields[3]} native resize unexpectedly contains driver bytes")
            if kind == "seed" and (int(fields[2]) != 0 or fields[3] != "seed" or fields[5] != "Seeded"):
                raise ProbeError(f"case {name!r} has a malformed seed step")
            if kind == "update" and fields[5] not in {"Drawn"} and not fields[5].startswith("ReconstructionRequired:"):
                raise ProbeError(f"step {fields[3]} has an invalid update outcome {fields[5]!r}")
            if kind in {"replay-complete", "replay-bounded"} and fields[5] not in {"Reconstructed", "Deferred"}:
                raise ProbeError(f"step {fields[3]} has an invalid replay outcome {fields[5]!r}")
            if kind == "native-resize" and fields[5] != "NativeResize":
                raise ProbeError(f"step {fields[3]} has an invalid native resize outcome {fields[5]!r}")
            for encoded, label in ((fields[8], "cement"), (fields[9], "live")):
                markers = [] if encoded == "-" else encoded.split(",")
                if any(not marker for marker in markers) or len(markers) != len(set(markers)):
                    raise ProbeError(f"step {fields[3]} has duplicate or empty {label} markers")
            current["steps"].append({
                "index": int(fields[2]),
                "label": fields[3],
                "kind": kind,
                "outcome": fields[5],
                "width": int(fields[6]),
                "height": int(fields[7]),
                "expected_cement": [] if fields[8] == "-" else fields[8].split(","),
                "expected_live": [] if fields[9] == "-" else fields[9].split(","),
                "cursor_mode": cursor_mode,
                "cursor_x": None if fields[11] == "-" else int(fields[11]),
                "cursor_coordinate": None if fields[12] == "-" else int(fields[12]),
                "cursor_anchor": None if fields[13] == "-" else fields[13],
                "shell_location": shell_location,
                "emission": None if fields[15] == "-" else fields[15],
                "resize_width": resize_width,
                "resize_height": resize_height,
                "bytes": bytes.fromhex(hex_bytes),
            })
        else:
            raise ProbeError(f"malformed driver-case output: {line!r}")
    if not records or any(not case["steps"] for case in records):
        raise ProbeError("driver exporter produced no cases or a case without checkpoints")
    if [case["name"] for case in records] != EXPECTED_CASES:
        raise ProbeError(f"driver exporter case order differs from contract: {[case['name'] for case in records]}")
    for case in records:
        if (case["width"], case["height"]) != EXPECTED_GEOMETRIES[case["name"]]:
            raise ProbeError(f"case {case['name']} exporter geometry disagrees with the fixture")
        if case["resize_envelope"] != (case["name"] in RESIZE_CASES):
            raise ProbeError(f"case {case['name']} has an unexpected resize-envelope setting")
        for index, step in enumerate(case["steps"]):
            if step["index"] != index:
                raise ProbeError(f"case {case['name']} checkpoint indices are not contiguous")
            if step["kind"] == "native-resize" and not case["resize_envelope"]:
                raise ProbeError(f"case {case['name']} resizes without a neighbor-pane envelope")
            if step["kind"] in {"replay-complete", "replay-bounded"}:
                if step["emission"] is None:
                    raise ProbeError(f"case {case['name']} replay omitted complete emission state")
            elif step["emission"] is not None:
                raise ProbeError(f"case {case['name']} non-replay step supplied an emission state")
            if step["cursor_mode"] == "absolute":
                if step["cursor_x"] >= step["width"] or step["cursor_coordinate"] >= step["height"]:
                    raise ProbeError(f"case {case['name']} has an out-of-range absolute cursor fixture")
            elif step["cursor_mode"] == "anchor":
                if step["cursor_anchor"] not in step["expected_live"]:
                    raise ProbeError(f"case {case['name']} cursor anchor is absent from expected live rows")
        first = case["steps"][0]
        if first["kind"] != "seed" or first["cursor_mode"] != "absolute":
            raise ProbeError(f"case {case['name']} must start with an absolute-cursor seed contract")
    return records


def build_exporter(artifact_dir: pathlib.Path, build_root: pathlib.Path) -> pathlib.Path:
    cargo = shutil.which("cargo")
    if cargo is None:
        raise ProbeError("cargo is unavailable")
    repo_root = pathlib.Path(__file__).resolve().parents[3]
    source = ENCODER_MANIFEST.parent / "src" / "bin" / "driver-sequences.rs"
    source_copy = artifact_dir / "exporter-source"
    (source_copy / "src" / "bin").mkdir(mode=0o700, parents=True)
    shutil.copy2(ENCODER_MANIFEST, source_copy / "Cargo.toml")
    shutil.copy2(ENCODER_MANIFEST.parent / "Cargo.lock", source_copy / "Cargo.lock")
    shutil.copy2(source, source_copy / "src" / "bin" / source.name)
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin:/usr/sbin:/sbin"),
        "HOME": str(pathlib.Path.home()),
        "CARGO_HOME": str(pathlib.Path.home() / ".cargo"),
        "RUSTUP_HOME": str(pathlib.Path.home() / ".rustup"),
        "LC_ALL": "C.UTF-8",
        "LANG": "C.UTF-8",
    }
    build_root.mkdir(mode=0o700, parents=True, exist_ok=True)
    command = [cargo, "build", "--offline", "--manifest-path", str(ENCODER_MANIFEST),
               "--bin", "driver-sequences", "--target-dir", str(build_root)]
    result = subprocess.run(command, cwd=repo_root, env=env, capture_output=True, timeout=180)
    write_json(artifact_dir / "exporter-build.json", {
        **command_record(command, result),
        "cwd": str(repo_root),
        "path_dependency": str(repo_root / "pluto-tui"),
        "manifest_sha256": hashlib.sha256(ENCODER_MANIFEST.read_bytes()).hexdigest(),
        "lock_sha256": hashlib.sha256((ENCODER_MANIFEST.parent / "Cargo.lock").read_bytes()).hexdigest(),
        "source_sha256": hashlib.sha256(source.read_bytes()).hexdigest(),
    })
    if result.returncode != 0:
        raise ProbeError(f"offline driver exporter build failed: {result.stderr.decode(errors='replace')}")
    return build_root / "debug" / "driver-sequences"


def run_exporter(binary: pathlib.Path, artifact_dir: pathlib.Path) -> list[dict[str, object]]:
    result = subprocess.run([str(binary)], cwd=HERE, capture_output=True, timeout=30)
    (artifact_dir / "driver-cases.tsv").write_bytes(result.stdout)
    (artifact_dir / "driver-exporter.stderr").write_bytes(result.stderr)
    if result.returncode != 0:
        raise ProbeError(f"driver exporter returned {result.returncode}: {result.stderr.decode(errors='replace')}")
    return parse_export(result.stdout)


class PersistentPair:
    def __init__(
        self,
        run: comparison.ProbeRun,
        tmux_bin: pathlib.Path,
        wezterm_bin: pathlib.Path,
        server_bin: pathlib.Path,
        case_dir: pathlib.Path,
        case: dict[str, object],
        timeout: float,
    ) -> None:
        self.run = run
        self.tmux_bin = tmux_bin
        self.wezterm_bin = wezterm_bin
        self.server_bin = server_bin
        self.case_dir = case_dir
        self.case = case
        self.timeout = timeout
        self.current_geometry = (int(case["width"]), int(case["height"]))
        self.runtime_root = pathlib.Path(tempfile.mkdtemp(prefix="drv-", dir=RUNTIME_BASE))
        self.tmux_root = self.runtime_root / "t"
        self.wez_root = self.runtime_root / "w"
        self.tmux_env: dict[str, str] = {}
        self.wez_env: dict[str, str] = {}
        self.tmux_socket = self.tmux_root / "tmux.sock"
        self.tmux_prefix = ["-S", str(self.tmux_socket), "-f", "/dev/null"]
        self.tmux_fifo = self.tmux_root / "input.fifo"
        self.wez_fifo = self.wez_root / "input.fifo"
        self.tmux_fd: int | None = None
        self.wez_fd: int | None = None
        self.tmux_started = False
        self.tmux_pane = ""
        self.wez_pane = ""
        self.wez_owned_panes: list[str] = []
        self.wez_config = self.wez_root / "config" / "config.lua"
        self.wez_workspace = f"pluto-driver-{uuid.uuid4().hex[:8]}"
        self.server: subprocess.Popen[bytes] | None = None
        self.server_stdout = None
        self.server_stderr = None
        self.snapshot_path = self.wez_root / "snapshots" / "snapshot.json"
        self.capture_identity: tuple[int, int, int] | None = None
        self.cleanup: list[dict[str, object]] = []
        self.cell_widths: dict[str, int] = {
            str(glyph): int(width) for glyph, width in case.get("cell_widths", {}).items()
        }
        try:
            os.chmod(self.runtime_root, 0o700)
            self.tmux_root.mkdir(mode=0o700)
            self.wez_root.mkdir(mode=0o700)
            self.tmux_env = comparison.base_env(self.tmux_root)
            self.wez_env = comparison.base_env(self.wez_root)
            os.mkfifo(self.tmux_fifo, 0o600)
            os.mkfifo(self.wez_fifo, 0o600)
            self.server_stdout = (case_dir / "wezterm-server.stdout").open("wb")
            self.server_stderr = (case_dir / "wezterm-server.stderr").open("wb")
        except BaseException as error:
            cleanup_steps: list[dict[str, object]] = []
            for name in ("server_stdout", "server_stderr"):
                stream = getattr(self, name)
                if stream is not None:
                    try:
                        stream.close()
                        cleanup_steps.append({"operation": f"close-{name}", "ok": True})
                    except OSError as close_error:
                        cleanup_steps.append({"operation": f"close-{name}", "error": str(close_error)})
            try:
                shutil.rmtree(self.runtime_root)
                cleanup_steps.append({"operation": "remove-runtime-root", "ok": True})
            except OSError as cleanup_error:
                cleanup_steps.append({"operation": "remove-runtime-root", "error": str(cleanup_error)})
            write_json(case_dir / "constructor-cleanup.json", {
                "initialization_error": f"{type(error).__name__}: {error}",
                "steps": cleanup_steps,
            })
            if any("error" in item for item in cleanup_steps):
                raise ProbeError(f"partial runtime setup failed and cleanup was incomplete: {cleanup_steps}") from error
            raise

    def require_tmux(self, args: list[str], label: str, timeout: float = 10) -> subprocess.CompletedProcess[bytes]:
        return self.run.require(
            str(self.tmux_bin), self.tmux_prefix + args, label,
            cwd=self.tmux_root, env=self.tmux_env, timeout=timeout,
        )

    def require_wezterm(self, args: list[str], label: str, timeout: float = 10) -> subprocess.CompletedProcess[bytes]:
        command = comparison.wezterm_cli(self.wezterm_bin, self.wez_config, *args)
        return self.run.require(
            str(self.wezterm_bin), command[1:], label,
            cwd=self.wez_root, env=self.wez_env, timeout=timeout,
        )

    def start_tmux(self) -> None:
        width = int(self.case["width"])
        height = int(self.case["height"])
        resize_envelope = bool(self.case["resize_envelope"])
        window_width, window_height = (81, 21) if resize_envelope else (width, height)
        session = f"d{uuid.uuid4().hex[:8]}"
        initial = self.require_tmux(
            ["new-session", "-d", "-P", "-F", "#{pane_id}",
             "-x", str(window_width), "-y", str(window_height), "-s", session,
             "/bin/sleep", "600"],
            "tmux:new-session-bootstrap",
        )
        self.tmux_started = True
        self.require_tmux(["set-option", "-g", "history-limit", str(comparison.TMUX_HISTORY_LIMIT)], "tmux:set-history-limit")
        self.require_tmux(["set-option", "-g", "default-terminal", "screen"], "tmux:set-default-terminal")
        self.require_tmux(["set-option", "-g", "status", "off"], "tmux:disable-status")
        bootstrap_pane = initial.stdout.decode("ascii").strip()
        session_id = self.require_tmux(
            ["display-message", "-p", "-t", bootstrap_pane, "#{session_id}"],
            "tmux:bootstrap-session-id",
        ).stdout.decode("ascii").strip()
        target = self.require_tmux(
            ["new-window", "-d", "-P", "-F", "#{pane_id}", "-t", session_id,
             "/bin/cat", str(self.tmux_fifo)],
            "tmux:new-window-cat",
        )
        self.tmux_pane = target.stdout.decode("ascii").strip()
        if not self.tmux_pane:
            raise ProbeError("tmux returned an empty persistent pane id")
        if resize_envelope:
            right = self.require_tmux(
                ["split-window", "-h", "-l", "40", "-t", self.tmux_pane, "/bin/sleep", "600"],
                "tmux:split-right-neighbor",
            )
            bottom = self.require_tmux(
                ["split-window", "-v", "-l", "10", "-t", self.tmux_pane, "/bin/sleep", "600"],
                "tmux:split-bottom-neighbor",
            )
            write_json(self.case_dir / "tmux-layout.json", {
                "target_pane": self.tmux_pane,
                "right_pane": right.stdout.decode("ascii").strip(),
                "bottom_pane": bottom.stdout.decode("ascii").strip(),
                "window_geometry": {"columns": window_width, "rows": window_height},
            })
        self.require_tmux(["kill-window", "-t", bootstrap_pane], "tmux:remove-bootstrap-window")
        actual = self.require_tmux(["display-message", "-p", "-t", self.tmux_pane,
                                    "#{pane_width} #{pane_height}"], "tmux:initial-geometry")
        if actual.stdout.decode("ascii").strip() != f"{width} {height}":
            raise ProbeError(f"tmux initial geometry differs from {width}x{height}: {actual.stdout!r}")
        help_text = self.require_tmux(["list-commands", "capture-pane"], "tmux:help:capture-pane")
        (self.case_dir / "tmux-command-help.txt").write_bytes(help_text.stdout)
        resize_help = self.require_tmux(["list-commands", "resize-pane"], "tmux:help:resize-pane")
        (self.case_dir / "tmux-resize-pane-help.txt").write_bytes(resize_help.stdout)
        self.tmux_fd = open_producer_fifo(self.tmux_fifo, time.monotonic() + self.timeout)
        write_json(self.case_dir / "tmux-environment.json", self.tmux_env)

    def start_wezterm(self) -> None:
        width = int(self.case["width"])
        height = int(self.case["height"])
        config_template = RESIZE_CONFIG_TEMPLATE if bool(self.case["resize_envelope"]) else CONFIG_TEMPLATE
        config_contents = config_template.read_text(encoding="utf-8")
        self.wez_config.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.wez_config.write_text(config_contents, encoding="utf-8")
        (self.case_dir / "wezterm-config.lua").write_text(config_contents, encoding="utf-8")
        self.wez_env.update({
            "WEZTERM_CONFIG_FILE": str(self.wez_config),
            "WEZTERM_CONFIG_DIR": str(self.wez_root / "config"),
            "WEZTERM_UNIX_SOCKET": str(self.wez_root / "wezterm.sock"),
            "PLUTO_WEZTERM_ROOT": str(self.wez_root),
            "PLUTO_WEZTERM_FIFO": str(self.wez_fifo),
            "PLUTO_WEZTERM_WORKSPACE": self.wez_workspace,
            "PLUTO_WEZTERM_COLUMNS": str(width),
            "PLUTO_WEZTERM_ROWS": str(height),
        })
        launch = [str(self.server_bin), "--config-file", str(self.wez_config)]
        write_json(self.case_dir / "wezterm-launch.json", {"command": launch, "env": self.wez_env})
        self.server = subprocess.Popen(
            launch, cwd=self.wez_root, env=self.wez_env, stdin=subprocess.DEVNULL,
            stdout=self.server_stdout, stderr=self.server_stderr, start_new_session=True,
        )
        deadline = time.monotonic() + self.timeout
        pane_file = self.wez_root / "pane-id.txt"
        while time.monotonic() < deadline:
            if self.server.poll() is not None:
                raise ProbeError(f"WezTerm mux server exited with status {self.server.returncode}")
            if (self.wez_root / "mux-startup.marker").exists() and pane_file.exists():
                self.wez_pane = pane_file.read_text(encoding="ascii").strip()
                break
            time.sleep(0.025)
        if not self.wez_pane:
            raise TimeoutError("WezTerm mux-startup did not create the persistent pane")
        self.wez_owned_panes = [self.wez_pane]
        pane_ids_file = self.wez_root / "pane-ids.json"
        if pane_ids_file.exists():
            layout = json.loads(pane_ids_file.read_text(encoding="utf-8"))
            target_id = str(layout.get("target_pane_id", ""))
            if target_id != self.wez_pane:
                raise ProbeError(f"WezTerm layout target {target_id!r} disagrees with pane-id file {self.wez_pane!r}")
            owned_ids = [target_id]
            for key in ("right_pane_id", "bottom_pane_id"):
                pane_id = str(layout.get(key, ""))
                if not pane_id:
                    raise ProbeError(f"WezTerm resize layout omitted {key}")
                owned_ids.append(pane_id)
            if len(set(owned_ids)) != len(owned_ids):
                raise ProbeError(f"WezTerm resize layout repeats owned pane ids: {owned_ids!r}")
            self.wez_owned_panes = owned_ids
            (self.case_dir / "wezterm-layout.json").write_text(
                json.dumps(layout, indent=2, sort_keys=True) + "\n", encoding="utf-8",
            )
        else:
            if bool(self.case["resize_envelope"]):
                raise ProbeError("WezTerm resize layout did not report its neighbor pane ids")
            self.wez_owned_panes = [self.wez_pane]
        self.wez_fd = open_producer_fifo(self.wez_fifo, deadline)
        listed = self.require_wezterm(["list", "--format", "json"], "wezterm:list-initial")
        (self.case_dir / "wezterm-list-initial.json").write_bytes(listed.stdout)
        panes = json.loads(listed.stdout.decode("utf-8"))
        matching = [pane for pane in panes if str(pane.get("pane_id")) == self.wez_pane]
        if len(matching) != 1:
            raise ProbeError(f"WezTerm initial list returned {len(matching)} panes for {self.wez_pane}")
        size = matching[0].get("size", {})
        if (size.get("cols"), size.get("rows")) != (width, height):
            raise ProbeError(f"WezTerm initial geometry differs from {width}x{height}: {size}")
        self.current_geometry = (width, height)

    def start(self) -> None:
        self.start_tmux()
        self.start_wezterm()

    def resize_native(self, step: dict[str, object], checkpoint: pathlib.Path) -> None:
        width = int(step["resize_width"])
        height = int(step["resize_height"])
        old_width, old_height = self.current_geometry
        if (width, height) == self.current_geometry:
            raise ProbeError("native resize step did not change geometry")
        tmux_resize = self.require_tmux(
            ["resize-pane", "-t", self.tmux_pane, "-x", str(width), "-y", str(height)],
            f"tmux:native-resize-{width}x{height}",
        )
        tmux_geometry = self.require_tmux(
            ["display-message", "-p", "-t", self.tmux_pane, "#{pane_width} #{pane_height}"],
            f"tmux:verify-resize-{width}x{height}",
        ).stdout.decode("ascii").strip()
        if tmux_geometry != f"{width} {height}":
            raise ProbeError(f"tmux pane resize reported {tmux_geometry!r}, expected {width} {height}")

        wez_resize_commands: list[dict[str, object]] = []
        for before, after, shrink, grow, axis in (
            (old_width, width, "Left", "Right", "width"),
            (old_height, height, "Up", "Down", "height"),
        ):
            delta = after - before
            if delta == 0:
                continue
            direction = grow if delta > 0 else shrink
            command_result = self.require_wezterm(
                ["adjust-pane-size", "--pane-id", self.wez_pane,
                 "--amount", str(abs(delta)), direction],
                f"wezterm:native-resize-{axis}-{width}x{height}",
            )
            wez_resize_commands.append({
                "axis": axis,
                "direction": direction,
                "amount": abs(delta),
                "stdout": command_result.stdout.decode(errors="replace"),
            })

        deadline = time.monotonic() + self.timeout
        listed: subprocess.CompletedProcess[bytes] | None = None
        while time.monotonic() < deadline:
            listed = self.require_wezterm(
                ["list", "--format", "json"],
                f"wezterm:verify-resize-{width}x{height}",
            )
            panes = json.loads(listed.stdout.decode("utf-8"))
            matching = [pane for pane in panes if str(pane.get("pane_id")) == self.wez_pane]
            if len(matching) == 1:
                size = matching[0].get("size", {})
                if (size.get("cols"), size.get("rows")) == (width, height):
                    break
            time.sleep(0.025)
        else:
            raise TimeoutError(f"WezTerm pane did not reach resized geometry {width}x{height}")
        if listed is None:
            raise ProbeError("WezTerm resize geometry check produced no list result")
        (checkpoint / "wezterm-list-after-native-resize.json").write_bytes(listed.stdout)
        write_json(checkpoint / "native-resize.json", {
            "from": {"columns": old_width, "rows": old_height},
            "to": {"columns": width, "rows": height},
            "tmux_command": ["resize-pane", "-t", self.tmux_pane, "-x", str(width), "-y", str(height)],
            "tmux_stdout": tmux_resize.stdout.decode(errors="replace"),
            "tmux_observed_geometry": tmux_geometry,
            "wezterm_adjustments": wez_resize_commands,
            "wezterm_list": json.loads(listed.stdout.decode("utf-8")),
        })
        self.current_geometry = (width, height)

    def deliver_and_capture(self, step: dict[str, object]) -> dict[str, object]:
        index = int(step["index"])
        label = str(step["label"])
        checkpoint = self.case_dir / f"checkpoint-{index:03d}-{label}"
        checkpoint.mkdir(mode=0o700)
        if step["kind"] == "native-resize":
            self.resize_native(step, checkpoint)
        marker = f"PLUTO-DRIVER-{self.case['name'].upper()}-{index:03d}-{uuid.uuid4().hex[:8]}"
        marker_bytes = f"\x1b]2;{marker}\x07".encode("ascii")
        delta = step["bytes"]
        if not isinstance(delta, bytes) or self.tmux_fd is None or self.wez_fd is None:
            raise ProbeError("driver step or persistent FIFO is unavailable")
        delivered = delta + marker_bytes
        (checkpoint / "driver-delta.bin").write_bytes(delta)
        (checkpoint / "sync-marker.bin").write_bytes(marker_bytes)
        (checkpoint / "delivered.bin").write_bytes(delivered)
        write_json(checkpoint / "step.json", {
            key: value for key, value in step.items() if key != "bytes"
        } | {
            "driver_delta_bytes": len(delta),
            "driver_delta_sha256": hashlib.sha256(delta).hexdigest(),
            "sync_marker": marker,
            "sync_marker_hex": marker_bytes.hex(),
            "delivered_sha256": hashlib.sha256(delivered).hexdigest(),
        })
        write_fifo(self.tmux_fd, delivered, time.monotonic() + self.timeout)
        write_fifo(self.wez_fd, delivered, time.monotonic() + self.timeout)
        (checkpoint / "wezterm-list-command.json").write_text(
            json.dumps(comparison.wezterm_cli(self.wezterm_bin, self.wez_config, "list", "--format", "json"), indent=2) + "\n",
            encoding="utf-8",
        )

        deadline = time.monotonic() + self.timeout
        while time.monotonic() < deadline:
            ready = self.require_tmux(
                ["display-message", "-p", "-t", self.tmux_pane,
                 "#{pane_title}|#{pane_width}|#{pane_height}"],
                f"tmux:wait-marker-{index:03d}",
            )
            fields = ready.stdout.decode("utf-8").rstrip("\r\n").split("|", 2)
            if len(fields) == 3 and fields[0] == marker:
                break
            time.sleep(0.025)
        else:
            raise TimeoutError(f"tmux did not parse checkpoint marker {marker!r}")

        width = int(step["width"])
        height = int(step["height"])
        tmux_captures = [
            comparison.parse_tmux_state(
                self.run, self.tmux_bin, self.tmux_socket, self.tmux_pane,
                width, height, marker, checkpoint, self.tmux_root, self.tmux_env, capture_number,
                self.cell_widths,
            )
            for capture_number in range(1, 4)
        ]
        tmux_signature_keys = (
            "geometry", "history_rows", "screen_rows", "history_row_count",
            "screen_row_count", "history_limit", "neutral_cursor", "pane_title",
        )
        tmux_signature = {key: tmux_captures[0][key] for key in tmux_signature_keys}
        for capture_number, capture in enumerate(tmux_captures[1:], start=2):
            signature = {key: capture[key] for key in tmux_signature_keys}
            if signature != tmux_signature:
                raise ProbeError(f"tmux quiet captures disagree at generation {capture_number}")
        tmux_capture = dict(tmux_captures[-1])
        tmux_capture["capture_count"] = len(tmux_captures)
        tmux_capture["capture_numbers"] = [capture["capture_number"] for capture in tmux_captures]
        for capture_number, capture in enumerate(tmux_captures, start=1):
            write_json(checkpoint / f"observation-tmux-{capture_number:03d}.json", capture)
        (checkpoint / "observation-tmux.json").write_text(
            json.dumps(tmux_capture, indent=2, sort_keys=True) + "\n", encoding="utf-8",
        )

        list_command = comparison.wezterm_cli(self.wezterm_bin, self.wez_config, "list", "--format", "json")
        captures, self.capture_identity = collect_quiet_captures(
            self.snapshot_path,
            checkpoint,
            f"step-{index:03d}",
            marker,
            self.capture_identity,
            self.timeout,
            list_command,
            self.wez_root,
            self.wez_env,
            self.wez_pane,
            expected_geometry=(width, height),
        )
        snapshot = captures[-1]
        dimensions, history, screen = capture_parts(
            snapshot, label, expected_geometry=(width, height), cell_widths=self.cell_widths,
        )
        cursor, vendor_cursor = cursor_observation(snapshot, dimensions)
        wez_observation = {
            "geometry": {"columns": width, "rows": height},
            "dimensions": dimensions,
            "history_rows": comparison.padded_rows(history, width, "WezTerm history", self.cell_widths),
            "screen_rows": comparison.padded_rows(screen, width, "WezTerm screen", self.cell_widths),
            "history_row_count": len(history),
            "scrollback_capacity": comparison.SCROLLBACK_LIMIT,
            "history_at_limit": len(history) >= comparison.SCROLLBACK_LIMIT,
            "history_truncated": False if len(history) < comparison.SCROLLBACK_LIMIT else None,
            "neutral_cursor": cursor,
            "cursor_vendor": vendor_cursor,
            "pane_title": snapshot["pane_title"],
            "capture_count": len(captures),
            "cli_cursor_agrees_with_lua": None,
        }
        listed = self.require_wezterm(["list", "--format", "json"], f"wezterm:list-after-{index:03d}")
        (checkpoint / "wezterm-list-after.json").write_bytes(listed.stdout)
        panes = json.loads(listed.stdout.decode("utf-8"))
        matching = [pane for pane in panes if str(pane.get("pane_id")) == self.wez_pane]
        if len(matching) != 1:
            raise ProbeError(f"WezTerm post-capture list returned {len(matching)} panes")
        cli_cursor = {
            "x": matching[0].get("cursor_x"),
            "y": matching[0].get("cursor_y"),
            "visible": {"Visible": True, "Hidden": False}.get(matching[0].get("cursor_visibility")),
        }
        wez_observation["cli_cursor"] = cli_cursor
        wez_observation["cli_cursor_agrees_with_lua"] = cli_cursor == cursor if None not in cli_cursor.values() else None
        if wez_observation["cli_cursor_agrees_with_lua"] is False:
            raise ProbeError(f"WezTerm CLI/Lua cursor mismatch: {cli_cursor!r} != {cursor!r}")
        (checkpoint / "observation-wezterm.json").write_text(
            json.dumps(wez_observation, indent=2, sort_keys=True) + "\n", encoding="utf-8",
        )

        comparison_result = comparison.compare_observations(wez_observation, tmux_capture)
        if step.get("physical_contract") == "live-frame":
            live_top = int(step["expected_live_top"])
            live_equal = (
                wez_observation["geometry"] == tmux_capture["geometry"]
                and wez_observation["screen_rows"][live_top:] == tmux_capture["screen_rows"][live_top:]
                and wez_observation["neutral_cursor"] == tmux_capture["neutral_cursor"]
            )
        else:
            live_equal = (
                wez_observation["geometry"] == tmux_capture["geometry"]
                and wez_observation["screen_rows"] == tmux_capture["screen_rows"]
                and wez_observation["neutral_cursor"] == tmux_capture["neutral_cursor"]
            )
        write_json(checkpoint / "comparison.json", comparison_result)
        if step.get("application") is True:
            violations = application_contract_violations(step, tmux_capture, wez_observation)
        else:
            violations = contract_violations(step, tmux_capture, wez_observation)
        write_json(checkpoint / "contract-violations.json", {"violations": violations})
        return {
            "index": index,
            "label": label,
            "equal": comparison_result["equal"],
            "live_equal": live_equal,
            "difference_count": len(comparison_result["differences"]),
            "first_difference": comparison_result["first_difference"],
            "contract_violations": violations,
            "artifacts": str(checkpoint.relative_to(self.case_dir)),
        }

    def close(self) -> list[dict[str, object]]:
        if self.tmux_started or self.tmux_socket.exists():
            command = self.tmux_prefix + ["kill-server"]
            try:
                result = self.run.command(
                    str(self.tmux_bin), command,
                    "tmux:cleanup", cwd=self.tmux_root, env=self.tmux_env, timeout=8,
                )
                self.cleanup.append({"operation": "tmux-kill-server", **command_record(command, result)})
            except Exception as error:
                self.cleanup.append({"operation": "tmux-kill-server", "command": command,
                                     "error": f"{type(error).__name__}: {error}"})
            self.tmux_started = False

        owned_panes = list(self.wez_owned_panes)
        if self.server is not None and self.server.poll() is None and self.wez_config.exists():
            command = comparison.wezterm_cli(self.wezterm_bin, self.wez_config, "list", "--format", "json")
            try:
                result = subprocess.run(command, cwd=self.wez_root, env=self.wez_env, capture_output=True, timeout=8)
                discovery = {"operation": "wezterm-discover-owned-panes", **command_record(command, result)}
                if result.returncode == 0:
                    panes = json.loads(result.stdout.decode("utf-8"))
                    matching_workspace = [pane for pane in panes
                                          if pane.get("workspace") == self.wez_workspace and "pane_id" in pane]
                    discovered = [str(pane["pane_id"]) for pane in matching_workspace]
                    discovery["discovered_pane_ids"] = discovered
                    owned_panes.extend(pane_id for pane_id in discovered if pane_id not in owned_panes)
                    if not self.wez_pane:
                        possible_targets = [str(pane["pane_id"]) for pane in matching_workspace
                                            if pane.get("title") == "cat"]
                        if len(possible_targets) == 1:
                            self.wez_pane = possible_targets[0]
                self.cleanup.append(discovery)
            except Exception as error:
                self.cleanup.append({"operation": "wezterm-discover-owned-panes", "command": command,
                                     "error": f"{type(error).__name__}: {error}"})
        if self.wez_pane and self.wez_pane in owned_panes:
            owned_panes = [pane_id for pane_id in owned_panes if pane_id != self.wez_pane]
            owned_panes.append(self.wez_pane)
        for pane_id in owned_panes:
            command = comparison.wezterm_cli(self.wezterm_bin, self.wez_config, "kill-pane", "--pane-id", pane_id)
            try:
                result = subprocess.run(command, cwd=self.wez_root, env=self.wez_env, capture_output=True, timeout=8)
                self.cleanup.append({"operation": "wezterm-kill-owned-pane", "pane_id": pane_id,
                                     **command_record(command, result)})
            except Exception as error:
                self.cleanup.append({"operation": "wezterm-kill-owned-pane", "pane_id": pane_id,
                                     "error": f"{type(error).__name__}: {error}"})
        for name in ("tmux_fd", "wez_fd"):
            fd = getattr(self, name)
            if fd is not None:
                try:
                    os.close(fd)
                    self.cleanup.append({"operation": f"close-{name}", "ok": True})
                except OSError as error:
                    self.cleanup.append({"operation": f"close-{name}", "error": str(error)})
                setattr(self, name, None)
        if self.server is not None and self.server.poll() is None:
            try:
                self.server.terminate()
                self.server.wait(timeout=5)
                self.cleanup.append({"operation": "wezterm-terminate-server", "returncode": self.server.returncode})
            except subprocess.TimeoutExpired:
                try:
                    self.server.kill()
                    self.server.wait(timeout=5)
                    self.cleanup.append({"operation": "wezterm-kill-server", "returncode": self.server.returncode})
                except Exception as error:
                    self.cleanup.append({"operation": "wezterm-kill-server",
                                         "error": f"{type(error).__name__}: {error}"})
            except Exception as error:
                self.cleanup.append({"operation": "wezterm-terminate-server",
                                     "error": f"{type(error).__name__}: {error}"})
        for name in ("server_stdout", "server_stderr"):
            stream = getattr(self, name)
            if stream is not None:
                try:
                    stream.close()
                    self.cleanup.append({"operation": f"close-{name}", "ok": True})
                except OSError as error:
                    self.cleanup.append({"operation": f"close-{name}", "error": str(error)})
        try:
            shutil.rmtree(self.runtime_root)
            self.cleanup.append({"operation": "remove-runtime-root", "ok": True})
        except OSError as error:
            self.cleanup.append({"operation": "remove-runtime-root", "error": str(error)})
        write_json(self.case_dir / "cleanup.json", {"steps": self.cleanup})
        return self.cleanup


def marker_list(rows: list[str], prefix: str) -> list[str]:
    tokens: list[str] = []
    for row in rows:
        cell = row.rstrip(" ")
        if prefix == "c" and len(cell) == 3 and cell[0] == "c" and cell[1:].isdigit():
            tokens.append(cell)
        elif prefix == "v" and len(cell) == 2 and cell[0] == "v" and cell[1].isdigit():
            tokens.append(cell)
    return tokens


def contract_violations(step: dict[str, object], tmux: dict[str, object], wezterm: dict[str, object]) -> list[dict[str, object]]:
    violations: list[dict[str, object]] = []
    expected_cement = step["expected_cement"]
    expected_live = step["expected_live"]
    expected_cursor_x = step["cursor_x"]
    cursor_mode = step["cursor_mode"]
    cursor_coordinate = step["cursor_coordinate"]
    cursor_anchor = step["cursor_anchor"]
    for name, observation in (("tmux", tmux), ("wezterm", wezterm)):
        actual_cement = marker_list(observation["history_rows"] + observation["screen_rows"], "c")
        actual_live = marker_list(observation["screen_rows"], "v")
        if actual_cement != expected_cement:
            violations.append({"terminal": name, "field": "cement_marker_order", "expected": expected_cement, "actual": actual_cement})
        if actual_live != expected_live:
            violations.append({"terminal": name, "field": "live_marker_order", "expected": expected_live, "actual": actual_live})
        shell_location = str(step["shell_location"])
        shell_history_count = sum(row.rstrip(" ") == "shell" for row in observation["history_rows"])
        shell_screen_count = sum(row.rstrip(" ") == "shell" for row in observation["screen_rows"])
        shell_history = shell_history_count > 0
        shell_screen = shell_screen_count > 0
        shell_count = shell_history_count + shell_screen_count
        if shell_location == "absent":
            if shell_count != 0:
                violations.append({"terminal": name, "field": "shell_location", "expected": "absent",
                                   "history_count": shell_history_count, "screen_count": shell_screen_count})
        else:
            expected_shell = {
                "screen": shell_count == 1 and shell_screen,
                "history": shell_count == 1 and shell_history,
                "either": shell_count == 1,
            }.get(shell_location, False)
            if not expected_shell:
                violations.append({"terminal": name, "field": "shell_location", "expected": shell_location,
                                   "history_count": shell_history_count, "screen_count": shell_screen_count})
        if cursor_mode != "none":
            matching_rows = [index for index, row in enumerate(observation["screen_rows"])
                             if row.rstrip(" ") == cursor_anchor]
            cursor = observation["neutral_cursor"]
            if cursor_mode == "absolute":
                expected_y = cursor_coordinate
                match_count = None
            elif cursor_mode == "anchor":
                expected_y = matching_rows[0] if len(matching_rows) == 1 else None
                match_count = len(matching_rows)
            else:
                raise ProbeError(f"unknown cursor contract mode {cursor_mode!r}")
            if cursor.get("x") != expected_cursor_x or cursor.get("y") != expected_y or cursor.get("visible") is not True:
                violations.append({"terminal": name, "field": "cursor_target", "mode": cursor_mode,
                                   "expected_x": expected_cursor_x, "anchor": cursor_anchor,
                                   "coordinate": cursor_coordinate, "anchor_match_count": match_count,
                                   "expected_y": expected_y,
                                   "actual": cursor})
    return violations


def application_contract_violations(
    step: dict[str, object], tmux: dict[str, object], wezterm: dict[str, object],
) -> list[dict[str, object]]:
    violations: list[dict[str, object]] = []
    if step.get("application_kind") == "glyph":
        expected_row = str(step["glyph_row"])
        expected_x = int(step["glyph_cursor_x"])
        for name, observation in (("tmux", tmux), ("wezterm", wezterm)):
            screen = observation["screen_rows"]
            cursor = observation["neutral_cursor"]
            if not screen or not run_fidelity.row_matches(screen[0], expected_row):
                violations.append({"terminal": name, "field": "glyph_row", "expected": expected_row,
                                   "actual": screen[0] if screen else None})
            if cursor != {"x": expected_x, "y": 0, "visible": True}:
                violations.append({"terminal": name, "field": "glyph_cursor",
                                   "expected": {"x": expected_x, "y": 0, "visible": True},
                                   "actual": cursor})
        return violations

    if step.get("physical_contract") == "geometry-only":
        return violations

    expected_markers = step.get("expected_marker_ids")
    expected_frame = step.get("expected_frame", {})
    expected_cursor = expected_frame.get("cursor") if isinstance(expected_frame, dict) else None
    expected_input_rows = step.get("expected_input_rows", [])
    expected_physical_rows = step.get("expected_physical_rows")
    expected_live_suffix = step.get("expected_live_suffix")
    expected_live_window = step.get("expected_live_window")
    expected_live_top = step.get("expected_live_top")
    width = int(step["width"])
    for name, observation in (("tmux", tmux), ("wezterm", wezterm)):
        all_rows = observation["history_rows"] + observation["screen_rows"]
        if expected_physical_rows is not None and all_rows != expected_physical_rows:
            first = next((index for index, (actual, expected) in enumerate(zip(all_rows, expected_physical_rows))
                          if actual != expected), min(len(all_rows), len(expected_physical_rows)))
            violations.append({
                "terminal": name,
                "field": "ordered_physical_frame_rows",
                "first_row": first,
                "actual_row_count": len(all_rows),
                "expected_row_count": len(expected_physical_rows),
                "actual_row": all_rows[first] if first < len(all_rows) else None,
                "expected_row": expected_physical_rows[first] if first < len(expected_physical_rows) else None,
            })
        if expected_live_suffix is not None:
            top = int(expected_live_top)
            actual_window = observation["screen_rows"][top:]
            if actual_window != expected_live_window:
                violations.append({"terminal": name, "field": "ordered_live_window",
                                   "top": top, "actual": actual_window,
                                   "expected": expected_live_window})
        if expected_markers is not None:
            actual_markers = [marker for row in all_rows for marker in re.findall(r"ANS[0-9]{2}", row)]
            if actual_markers != expected_markers:
                violations.append({"terminal": name, "field": "application_marker_order",
                                   "expected": expected_markers, "actual": actual_markers})
        for required in expected_input_rows:
            count = sum(run_fidelity.row_matches(row, required) for row in observation["screen_rows"])
            if count != 1:
                violations.append({"terminal": name, "field": "multiline_input_row",
                                   "expected": required, "screen_matches": count})
        if isinstance(expected_cursor, dict):
            if expected_live_suffix is not None:
                expected_y = int(expected_live_top) + len(expected_live_suffix) - 1 - int(expected_cursor["rows_up"])
            else:
                expected_y = expected_cursor["y"]
            expected_neutral = {"x": expected_cursor["x"], "y": expected_y, "visible": True}
            if observation["neutral_cursor"] != expected_neutral:
                violations.append({"terminal": name, "field": "application_cursor",
                                   "expected": expected_neutral, "actual": observation["neutral_cursor"]})
        if expected_markers:
            first_row = "ANS begin long-transcript-word" if width == 40 else "ANS begin"
            for marker in expected_markers:
                exact = first_row.replace("ANS", marker)
                matching = [row for row in all_rows if marker in row]
                if len(matching) != 1 or not run_fidelity.row_matches(matching[0], exact):
                    violations.append({"terminal": name, "field": "wrapped_transcript_row",
                                       "marker": marker, "expected": exact,
                                       "actual": matching})
    return violations


def build_application_export(
    export_path: pathlib.Path, artifact_dir: pathlib.Path, existing_export: pathlib.Path | None,
) -> dict[str, object]:
    if existing_export is not None:
        source_path = existing_export.resolve(strict=True)
        shutil.copy2(source_path, export_path)
        record: dict[str, object] = {
            "mode": "development-export-replay",
            "source_export": str(source_path),
            "source_sha256": hashlib.sha256(source_path.read_bytes()).hexdigest(),
        }
    else:
        cargo = shutil.which("cargo")
        if cargo is None:
            raise ProbeError("cargo is unavailable for the application test exporter")
        repo_root = pathlib.Path(__file__).resolve().parents[3]
        source = repo_root / "pluto-cli" / "src" / "runtime" / "renderer.rs"
        tool_env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin:/usr/sbin:/sbin"),
            "HOME": str(pathlib.Path.home()),
            "CARGO_HOME": str(pathlib.Path.home() / ".cargo"),
            "RUSTUP_HOME": str(pathlib.Path.home() / ".rustup"),
            "LC_ALL": "C.UTF-8",
            "LANG": "C.UTF-8",
            "PLUTO_TERMINAL_EXPORT_FILE": str(export_path),
        }
        test_name = "runtime::renderer::coordination_tests::export_headless_application_wrap_fixture"
        command = [cargo, "test", "--locked", "--offline", "-p", "pluto-cli", "--lib",
                   test_name, "--", "--ignored", "--exact"]
        result = subprocess.run(command, cwd=repo_root, env=tool_env, capture_output=True, timeout=240)
        (artifact_dir / "application-exporter.stdout").write_bytes(result.stdout)
        (artifact_dir / "application-exporter.stderr").write_bytes(result.stderr)
        record = {
            "mode": "fresh-real-test-exporter",
            **command_record(command, result),
            "cwd": str(repo_root),
            "source": str(source),
            "source_sha256": hashlib.sha256(source.read_bytes()).hexdigest(),
            "export_sha256": hashlib.sha256(export_path.read_bytes()).hexdigest() if export_path.exists() else None,
        }
        output = result.stdout.decode(errors="replace")
        if (result.returncode != 0 or not export_path.is_file()
                or "running 1 test" not in output
                or f"test {test_name} ... ok" not in output):
            write_json(artifact_dir / "application-exporter.json", record)
            raise ProbeError(
                "application exporter did not run exactly the expected test and write its export: "
                f"returncode={result.returncode}, output={output!r}, stderr={result.stderr.decode(errors='replace')!r}"
            )
    (artifact_dir / "application-export.json").write_bytes(export_path.read_bytes())
    write_json(artifact_dir / "application-exporter.json", record)
    return load_application_export(export_path)


def run_application_case(
    probe: comparison.ProbeRun,
    tmux_bin: pathlib.Path,
    wezterm_bin: pathlib.Path,
    server_bin: pathlib.Path,
    artifact_dir: pathlib.Path,
    fixture: dict[str, object],
    timeout: float,
    check_mode: bool,
) -> tuple[dict[str, object], list[dict[str, object]]]:
    case_name = str(fixture["name"])
    case_dir = artifact_dir / case_name
    case_dir.mkdir(mode=0o700)
    write_json(case_dir / "case.json", {
        key: value for key, value in fixture.items()
        if key not in {"steps", "cell_widths", "glyph_probes", "fixed_width_controls"}
    } | {
        "cell_widths": fixture["cell_widths"],
        "fixed_width_controls": fixture["fixed_width_controls"],
        "glyph_probes": fixture["glyph_probes"],
        "step_count": len(fixture["steps"]),
    })
    pair: PersistentPair | None = None
    checkpoint_results: list[dict[str, object]] = []
    failures: list[dict[str, object]] = []
    cleanup: list[dict[str, object]] = []
    runtime_root_cleaned: bool | None = None
    try:
        pair = PersistentPair(
            probe, tmux_bin, wezterm_bin, server_bin, case_dir, fixture, timeout,
        )
        pair.start()
        for step in fixture["steps"]:
            checkpoint = pair.deliver_and_capture(step)
            checkpoint_results.append(checkpoint)
            if checkpoint["contract_violations"]:
                failures.append({"checkpoint": step["label"], "kind": "contract",
                                 "violations": checkpoint["contract_violations"]})
            if (
                (not checkpoint["equal"] and step["physical_contract"] == "full-frame")
                or (not checkpoint["live_equal"] and step["physical_contract"] == "live-frame")
            ):
                failures.append({"checkpoint": step["label"], "kind": "terminal-parity",
                                 "first_difference": checkpoint["first_difference"]})
            if check_mode and failures:
                write_json(case_dir / "check-failures-so-far.json", failures)
        if failures:
            write_json(case_dir / "measurement-differences.json", failures)
    except Exception as error:
        failures.append({"kind": "infrastructure",
                         "error": f"{type(error).__name__}: {error}"})
        write_json(case_dir / "infrastructure-failure.json", failures[-1])
        constructor_receipt = case_dir / "constructor-cleanup.json"
        if pair is None and constructor_receipt.exists():
            constructor_cleanup = json.loads(constructor_receipt.read_text(encoding="utf-8")).get("steps", [])
            cleanup = constructor_cleanup
            runtime_root_cleaned = any(
                item.get("operation") == "remove-runtime-root" and item.get("ok") is True
                for item in constructor_cleanup
            )
    finally:
        if pair is not None:
            cleanup = pair.close()
            runtime_root_cleaned = any(
                item.get("operation") == "remove-runtime-root" and item.get("ok") is True
                for item in cleanup
            )
            cleanup_failures = [
                item for item in cleanup
                if "error" in item or (
                    item.get("operation") in {
                        "tmux-kill-server", "wezterm-kill-pane", "wezterm-kill-owned-pane",
                        "wezterm-discover-owned-panes",
                    } and item.get("returncode", 0) != 0
                )
            ]
            if cleanup_failures:
                failures.append({"kind": "cleanup", "steps": cleanup_failures})
    result = {
        "name": case_name,
        "checkpoints": checkpoint_results,
        "contract_violation_count": sum(len(item["contract_violations"]) for item in checkpoint_results),
        "difference_count": sum(not item["equal"] for item in checkpoint_results),
        "runtime_root_cleaned": runtime_root_cleaned,
        "cleanup": cleanup,
        "artifacts": f"{case_name}/",
    }
    write_json(case_dir / "results.json", result)
    return result, failures


def load_application_export(path: pathlib.Path) -> dict[str, object]:
    document = json.loads(path.read_text(encoding="utf-8"))
    if document.get("schema") != "pluto.application-wrap.v1":
        raise ProbeError(f"unsupported application export schema: {document.get('schema')!r}")
    controls = {int(item["width"]): item for item in document.get("fixed_width_controls", [])}
    expected_responses = {
        40: ["ANS00 begin long-transcript-word"],
        32: ["ANS00 begin"],
    }
    expected_cursors = {
        40: {"x": 18, "rows_up": 2, "y": 7},
        32: {"x": 18, "rows_up": 3, "y": 6},
    }
    expected_input_rows = {
        40: [
            "│ ❯ INPUT-LINE-ONE                    │",
            "│ INPUT-LINE-TWO                      │",
            "│ INPUT-LINE-THREE                    │",
        ],
        32: [
            "│ ❯ INPUT-LINE-ONE            │",
            "│ INPUT-LINE-TWO              │",
            "│ INPUT-LINE-THREE            │",
        ],
    }
    if set(controls) != set(expected_responses):
        raise ProbeError(f"application export is missing fixed width controls: {sorted(controls)}")
    for width, rows in expected_responses.items():
        control = controls[width]
        if control.get("response_rows") != rows or control.get("cursor") != expected_cursors[width]:
            raise ProbeError(f"application fixed width control changed at {width}: {control!r}")
        input_rows = control.get("input_rows", [])
        if input_rows != expected_input_rows[width]:
            raise ProbeError(f"application multiline caret control is incomplete at {width}: {input_rows!r}")

    glyph_probes = document.get("glyph_probes")
    if not isinstance(glyph_probes, list) or not glyph_probes:
        raise ProbeError("application export has no direct Crossterm glyph probes")
    cell_widths: dict[str, int] = {}
    for probe in glyph_probes:
        glyph = str(probe["glyph"])
        width = int(probe["cell_width"])
        if len(glyph) != 1 or width not in {1, 2} or glyph in cell_widths:
            raise ProbeError(f"invalid or repeated finite glyph-width entry: {probe!r}")
        if int(probe["expected_cursor_x"]) != 2 + width or probe["expected_row"] != f"A{glyph}B":
            raise ProbeError(f"glyph probe expectation disagrees with its scalar width: {probe!r}")
        encoded = bytes.fromhex(str(probe["bytes_hex"]))
        if glyph.encode("utf-8") not in encoded:
            raise ProbeError(f"glyph probe bytes do not contain UTF-8 {glyph!r}")
        cell_widths[glyph] = width

    checkpoints = document.get("checkpoints")
    expected_labels = [
        "initial-update-40", "bounded-replay-40", "append-after-bounded-40",
        "native-resize-32", "resize-preview-32", "resize-replay-32",
        "native-resize-40", "resize-preview-40", "resize-replay-40",
    ]
    if not isinstance(checkpoints, list) or [item.get("label") for item in checkpoints] != expected_labels:
        raise ProbeError("application export checkpoint set/order differs from the fixed lifecycle")
    expected_kinds = ["update", "replay", "update", "native-resize", "update",
                      "replay", "native-resize", "update", "replay"]
    expected_contracts = ["full-frame", "full-frame", "full-frame", "geometry-only",
                          "live-frame", "full-frame", "geometry-only", "live-frame",
                          "full-frame"]
    for index, (checkpoint, kind, physical_contract) in enumerate(
        zip(checkpoints, expected_kinds, expected_contracts, strict=True)
    ):
        if checkpoint.get("index") != index:
            raise ProbeError(f"application checkpoint index is not contiguous at {checkpoint.get('label')!r}")
        if checkpoint.get("kind") != kind:
            raise ProbeError(f"application checkpoint action kind is invalid at {checkpoint.get('label')!r}")
        details = checkpoint.get("details")
        if not isinstance(details, dict) or details.get("physical_contract") != physical_contract:
            raise ProbeError(
                f"application checkpoint physical contract is invalid at {checkpoint.get('label')!r}"
            )
    first_replay_markers = checkpoints[1]["details"].get("expected_marker_ids")
    append_markers = checkpoints[2]["details"].get("expected_marker_ids")
    if not first_replay_markers or append_markers != [*first_replay_markers, "ANS10"]:
        raise ProbeError("ordinary append obligation does not preserve the bounded subset plus ANS10")

    def frame_line_groups(frame: dict[str, object]) -> tuple[list[dict[str, object]], list[dict[str, object]]]:
        lines = frame.get("lines")
        if not isinstance(lines, list):
            raise ProbeError("application checkpoint frame has no ordered lines")
        cement: list[dict[str, object]] = []
        live: list[dict[str, object]] = []
        for line in lines:
            text = str(line["text"])
            width = comparison.cell_count(text, cell_widths)
            if width != int(line["cells"]):
                raise ProbeError(f"frame line cell width disagrees with finite glyph probes: {text!r}")
            if int(frame["geometry"]["columns"]) < width:
                raise ProbeError(f"frame line exceeds its explicit width: {text!r}")
            if line["region"] == "cement":
                if line.get("cement_id") is None:
                    raise ProbeError("cement frame row omitted its cement id")
                cement.append(line)
            else:
                if line.get("cement_id") is not None:
                    raise ProbeError("non-cement frame row unexpectedly carries a cement id")
                live.append(line)
        return cement, live

    bounded_cement, _ = frame_line_groups(checkpoints[1]["expected_frame"])
    watermark = checkpoints[1]["details"]["replay"]["emission"]
    watermark_id = int(watermark["emitted_cement"])
    watermark_rows = int(watermark["emitted_rows"])
    append_cement, _append_live = frame_line_groups(checkpoints[2]["expected_frame"])
    observed_rows_at_watermark = 0
    new_canonical_cement: list[dict[str, object]] = []
    for line in append_cement:
        cement_id = int(line["cement_id"])
        if cement_id == watermark_id:
            include = observed_rows_at_watermark >= watermark_rows
            observed_rows_at_watermark += 1
        else:
            include = cement_id > watermark_id
        if include:
            new_canonical_cement.append(line)
    if not new_canonical_cement or "ANS10" not in " ".join(str(line["text"]) for line in new_canonical_cement):
        raise ProbeError("bounded ordinary append fixture did not export a new canonical cement tail")

    steps: list[dict[str, object]] = []
    for index, checkpoint in enumerate(checkpoints):
        width = int(checkpoint["width"])
        height = int(checkpoint["height"])
        if (width, height) not in {(40, 10), (32, 10)}:
            raise ProbeError(f"application checkpoint has unexpected geometry: {checkpoint['label']}")
        details = checkpoint["details"]
        frame = checkpoint["expected_frame"]
        cement_lines, live_lines = frame_line_groups(frame)
        if checkpoint["kind"] != "native-resize":
            live_text = [str(line["text"]) for line in live_lines]
            fixed_live = application_expectations.live(width)
            if live_text != fixed_live:
                raise ProbeError(
                    f"application live rows differ from fixed width-{width} content control "
                    f"at {checkpoint['label']}: {live_text!r} != {fixed_live!r}"
                )
            if details["physical_contract"] == "full-frame":
                if checkpoint["label"] == "append-after-bounded-40":
                    owed_cement = [line["text"] for line in bounded_cement + new_canonical_cement]
                else:
                    owed_cement = [str(line["text"]) for line in cement_lines]
                fixed_cement = application_expectations.cement(str(checkpoint["label"]))
                if owed_cement != fixed_cement:
                    raise ProbeError(
                        f"application cement rows differ from fixed obligation at "
                        f"{checkpoint['label']}: {owed_cement!r} != {fixed_cement!r}"
                    )
        expected_input = []
        if checkpoint["kind"] != "native-resize":
            expected_input = [
                line["text"] for line in frame.get("lines", [])
                if line.get("region") in {"input-chrome", "input-content"}
                and "INPUT-LINE" in line.get("text", "")
            ]
            if len(expected_input) != 3:
                raise ProbeError(f"application checkpoint lost its three expected input rows: {checkpoint['label']}")
        step = {
            "index": index,
            "label": str(checkpoint["label"]),
            "kind": str(checkpoint["kind"]),
            "width": width,
            "height": height,
            "bytes": bytes.fromhex(str(checkpoint["bytes_hex"])),
            "application": True,
            "application_kind": "ui",
            "physical_contract": str(details["physical_contract"]),
            "expected_marker_ids": details.get("expected_marker_ids"),
            "expected_frame": frame,
            "expected_input_rows": expected_input,
            "expected_physical_rows": None,
            "expected_live_suffix": None,
            "expected_live_window": None,
            "expected_live_top": None,
            "resize_width": int(details["resize_to"]["columns"]) if "resize_to" in details else None,
            "resize_height": int(details["resize_to"]["rows"]) if "resize_to" in details else None,
            "expected_cement": [],
            "expected_live": [],
            "cursor_mode": "none",
            "cursor_x": None,
            "cursor_coordinate": None,
            "cursor_anchor": None,
            "shell_location": "absent",
            "emission": None,
        }
        if details["physical_contract"] == "full-frame":
            rows = [*owed_cement, *live_text]
            step["expected_physical_rows"] = comparison.padded_rows(
                rows, width, f"expected {checkpoint['label']}", cell_widths,
            )
        elif details["physical_contract"] == "live-frame":
            live_top = details.get("expected_live_top")
            if not isinstance(live_top, int) or live_top < 0:
                raise ProbeError(f"application preview has no fixed live origin: {checkpoint['label']}")
            live_rows = comparison.padded_rows(
                [str(line["text"]) for line in frame.get("lines", [])],
                width, f"expected live frame {checkpoint['label']}", cell_widths,
            )
            if live_top + len(live_rows) > height:
                raise ProbeError(f"application live frame exceeds its fixed origin: {checkpoint['label']}")
            if checkpoint["label"] in {"resize-preview-32", "resize-preview-40"} and live_top != 2:
                raise ProbeError(f"application resize preview origin changed: {checkpoint['label']}")
            step["expected_live_suffix"] = comparison.padded_rows(
                live_text,
                width, f"expected live rows {checkpoint['label']}", cell_widths,
            )
            step["expected_live_top"] = live_top
            trailing_blanks = height - live_top - len(live_rows)
            step["expected_live_window"] = [
                *live_rows,
                *([" " * width] * trailing_blanks),
            ]
        steps.append(step)
    for probe in glyph_probes:
        steps.append({
            "index": len(steps),
            "label": f"glyph-{ord(str(probe['glyph'])):04x}",
            "kind": "update",
            "width": 40,
            "height": 10,
            "bytes": bytes.fromhex(str(probe["bytes_hex"])),
            "application": True,
            "application_kind": "glyph",
            "glyph_row": str(probe["expected_row"]),
            "glyph_cursor_x": int(probe["expected_cursor_x"]),
            "physical_contract": "full-frame",
            "expected_cement": [],
            "expected_live": [],
            "cursor_mode": "none",
            "cursor_x": None,
            "cursor_coordinate": None,
            "cursor_anchor": None,
            "shell_location": "absent",
            "emission": None,
        })
    return {
        "name": "application-width-lifecycle",
        "width": 40,
        "height": 10,
        "resize_envelope": True,
        "cell_widths": cell_widths,
        "steps": steps,
        "fixed_width_controls": controls,
        "glyph_probes": glyph_probes,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", required=True, type=pathlib.Path)
    parser.add_argument("--wezterm", required=True, type=pathlib.Path)
    parser.add_argument("--tmux", type=pathlib.Path, default=None)
    parser.add_argument("--artifacts", type=pathlib.Path, default=ARTIFACTS)
    parser.add_argument("--timeout-seconds", type=float, default=30)
    parser.add_argument("--check", action="store_true",
                        help="run the production-byte and application fixtures as a failing opt-in gate")
    parser.add_argument("--application-wrap", action="store_true",
                        help="run only a fresh reducer-driven application fixture as a measurement")
    parser.add_argument("--application-export", type=pathlib.Path,
                        help="development-only neutral JSON export replay; with --check, gate its real terminal observations")
    args = parser.parse_args()
    if args.application_wrap and (args.check or args.application_export is not None):
        parser.error("--application-wrap cannot be combined with --check or --application-export")

    server_bin = args.server.resolve(strict=True)
    wezterm_bin = args.wezterm.resolve(strict=True)
    tmux_candidate = args.tmux
    if tmux_candidate is None:
        located_tmux = shutil.which("tmux")
        if located_tmux is None:
            raise ProbeError("tmux is unavailable")
        tmux_candidate = pathlib.Path(located_tmux)
    tmux_bin = tmux_candidate.resolve(strict=True)
    artifacts_root = args.artifacts.resolve()
    artifacts_root.mkdir(mode=0o700, parents=True, exist_ok=True)
    run_id = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ") + f"-{os.getpid()}-{uuid.uuid4().hex[:8]}"
    artifact_dir = artifacts_root / run_id
    artifact_dir.mkdir(mode=0o700)
    version_results = {}
    for name, command in (("tmux", [str(tmux_bin), "-V"]),
                          ("wezterm", [str(wezterm_bin), "--version"]),
                          ("wezterm_server", [str(server_bin), "--version"])):
        version_result = subprocess.run(command, capture_output=True, timeout=10)
        version_results[name] = {
            "command": command,
            "returncode": version_result.returncode,
            "stdout": version_result.stdout.decode(errors="replace"),
            "stderr": version_result.stderr.decode(errors="replace"),
        }
    (artifact_dir / "versions.json").write_text(json.dumps({
        "python": os.sys.version,
        "platform": platform.platform(),
        "tmux": str(tmux_bin),
        "wezterm": str(wezterm_bin),
        "wezterm_server": str(server_bin),
        "version_results": version_results,
    }, indent=2) + "\n", encoding="utf-8")
    gate_failures: list[dict[str, object]] = []
    if args.check:
        pinned = {
            "tmux": "tmux 3.6b",
            "wezterm": "wezterm 20240203-110809-5046fc22",
            "wezterm_server": "wezterm-mux-server 20240203-110809-5046fc22",
        }
        for name, expected in pinned.items():
            result = version_results[name]
            stdout = str(result["stdout"]).strip()
            if result["returncode"] != 0 or stdout != expected:
                gate_failures.append({"kind": "wrong-binary-version", "binary": name,
                                      "expected": expected, "actual": result})
        if gate_failures:
            write_json(artifact_dir / "check-failures.json", gate_failures)
            write_json(artifact_dir / "run.json", {
                "run_id": run_id, "status": "failed", "results": [],
                "infrastructure_failures": [], "check_failures": gate_failures,
            })
            print(artifact_dir)
            return 1
    RUNTIME_BASE.mkdir(mode=0o700, parents=True, exist_ok=True)
    build_root = pathlib.Path(tempfile.mkdtemp(prefix="drvb-", dir=RUNTIME_BASE))
    status = "measured"
    infrastructure_failures: list[dict[str, str]] = []
    results: list[dict[str, object]] = []
    probe = comparison.ProbeRun(artifact_dir, wezterm_bin, server_bin, tmux_bin)
    application_only = args.application_wrap or args.application_export is not None
    if application_only:
        application_failures: list[dict[str, object]] = []
        try:
            export_path = artifact_dir / "application-export.json"
            fixture = build_application_export(export_path, artifact_dir, args.application_export)
            result, application_failures = run_application_case(
                probe, tmux_bin, wezterm_bin, server_bin, artifact_dir,
                fixture, args.timeout_seconds, args.check,
            )
            results.append(result)
        except Exception as error:
            infrastructure_failures.append({
                "case": "application-width-lifecycle",
                "error": f"{type(error).__name__}: {error}",
            })
            write_json(artifact_dir / "failure.json", infrastructure_failures[-1])
        build_cleanup: dict[str, object]
        try:
            shutil.rmtree(build_root)
            build_cleanup = {"operation": "remove-exporter-target", "ok": True}
        except OSError as error:
            build_cleanup = {"operation": "remove-exporter-target", "error": str(error)}
            infrastructure_failures.append({"case": "application-width-lifecycle", "error": str(error)})
        if application_failures and args.check:
            gate_failures.extend(application_failures)
        infrastructure_failures.extend(
            {"case": "application-width-lifecycle", **failure}
            for failure in application_failures if failure.get("kind") in {"infrastructure", "cleanup"}
        )
        status = "failed" if gate_failures else (
            "measured_with_infrastructure_failures" if infrastructure_failures else "measured"
        )
        if application_failures:
            write_json(artifact_dir / "application-failures.json", application_failures)
        write_json(artifact_dir / "run.json", {
            "run_id": run_id,
            "started_utc": run_id.split("-", 1)[0],
            "finished_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
            "status": status,
            "results": results,
            "application_failures": application_failures,
            "infrastructure_failures": infrastructure_failures,
            "check_failures": gate_failures,
            "cleanup": build_cleanup,
        })
        print(artifact_dir)
        return 1 if status != "measured" else 0
    try:
        exporter = build_exporter(artifact_dir, build_root)
        cases = run_exporter(exporter, artifact_dir)
        write_json(artifact_dir / "case-index.json", [
            {key: value for key, value in case.items() if key != "steps"} for case in cases
        ])
        for case in cases:
            case_name = str(case["name"])
            case_dir = artifact_dir / case_name
            case_dir.mkdir(mode=0o700)
            case_record = {key: value for key, value in case.items() if key != "steps"}
            case_record["step_count"] = len(case["steps"])
            write_json(case_dir / "case.json", case_record)
            pair: PersistentPair | None = None
            checkpoint_results: list[dict[str, object]] = []
            case_cleanup: list[dict[str, object]] = []
            runtime_root_cleaned: bool | None = None
            try:
                pair = PersistentPair(probe, tmux_bin, wezterm_bin, server_bin, case_dir, case, args.timeout_seconds)
                pair.start()
                for step in case["steps"]:
                    checkpoint_results.append(pair.deliver_and_capture(step))
            except Exception as error:
                status = "measured_with_infrastructure_failures"
                infrastructure_failures.append({"case": case_name, "error": f"{type(error).__name__}: {error}"})
                write_json(case_dir / "infrastructure-failure.json", infrastructure_failures[-1])
                constructor_receipt = case_dir / "constructor-cleanup.json"
                if pair is None and constructor_receipt.exists():
                    constructor_cleanup = json.loads(constructor_receipt.read_text(encoding="utf-8")).get("steps", [])
                    case_cleanup = constructor_cleanup
                    runtime_root_cleaned = any(
                        item.get("operation") == "remove-runtime-root" and item.get("ok") is True
                        for item in constructor_cleanup
                    )
            finally:
                if pair is not None:
                    cleanup = pair.close()
                    case_cleanup = cleanup
                    runtime_root_cleaned = any(
                        item.get("operation") == "remove-runtime-root" and item.get("ok") is True
                        for item in cleanup
                    )
                    if any(
                        "error" in step
                        or (
                            step.get("operation") in {
                                "tmux-kill-server", "wezterm-kill-pane", "wezterm-kill-owned-pane",
                                "wezterm-discover-owned-panes",
                            }
                            and step.get("returncode", 0) != 0
                        )
                        for step in cleanup
                    ):
                        status = "measured_with_infrastructure_failures"
                        infrastructure_failures.append({"case": case_name, "error": "cleanup failure"})
            result = {"name": case_name, "checkpoints": checkpoint_results,
                      "contract_violation_count": sum(len(item["contract_violations"]) for item in checkpoint_results),
                      "difference_count": sum(not item["equal"] for item in checkpoint_results),
                      "runtime_root_cleaned": runtime_root_cleaned,
                      "cleanup": case_cleanup,
                      "artifacts": f"{case_name}/"}
            results.append(result)
            if args.check:
                for checkpoint in checkpoint_results:
                    if checkpoint["contract_violations"] or not checkpoint["equal"]:
                        gate_failures.append({
                            "case": case_name,
                            "checkpoint": checkpoint["label"],
                            "contract_violations": checkpoint["contract_violations"],
                            "first_difference": checkpoint["first_difference"],
                        })
            write_json(artifact_dir / "results.json", {
                "run_id": run_id,
                "status": status,
                "results": results,
                "infrastructure_failures": infrastructure_failures,
            })
        if infrastructure_failures:
            status = "measured_with_infrastructure_failures"
        if args.check:
            fixture = build_application_export(
                artifact_dir / "application-export-fresh.json", artifact_dir, None,
            )
            application_result, application_failures = run_application_case(
                probe, tmux_bin, wezterm_bin, server_bin, artifact_dir,
                fixture, args.timeout_seconds, True,
            )
            results.append(application_result)
            gate_failures.extend(application_failures)
            infrastructure_failures.extend(
                {"case": "application-width-lifecycle", **failure}
                for failure in application_failures if failure.get("kind") in {"infrastructure", "cleanup"}
            )
            if application_failures:
                write_json(artifact_dir / "application-failures.json", application_failures)
            if gate_failures:
                status = "failed"
    except Exception as error:
        status = "failed"
        write_json(artifact_dir / "failure.json", {"error": f"{type(error).__name__}: {error}"})
    cleanup: dict[str, object]
    try:
        shutil.rmtree(build_root)
        cleanup = {"operation": "remove-exporter-target", "ok": True}
    except OSError as error:
        cleanup = {"operation": "remove-exporter-target", "error": str(error)}
        status = "measured_with_infrastructure_failures"
    write_json(artifact_dir / "run.json", {
        "run_id": run_id,
        "started_utc": run_id.split("-", 1)[0],
        "finished_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
        "status": status,
        "results": results,
        "infrastructure_failures": infrastructure_failures,
        "check_failures": gate_failures,
        "cleanup": cleanup,
        "runtime_roots_cleaned_per_case": all(
            result["runtime_root_cleaned"] is not False for result in results
        ),
    })
    print(artifact_dir)
    return 1 if status != "measured" else 0


if __name__ == "__main__":
    raise SystemExit(main())
